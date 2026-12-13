//! crates.io version resolution and docs.rs prebuilt rustdoc JSON fetching.

use crate::cache::{
    CacheSlot, CachedDocs, DocsCache, INDEX_CHECK_INTERVAL, VERSION_RESOLUTION_TTL,
    find_package_cache_dir, marker_remaining_ttl, write_atomic,
};
use crate::domain::{CrateName, CrateVersion, VersionSpec};
use reqwest::StatusCode;
use semver::{Version, VersionReq};
use serde::Deserialize;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use thiserror::Error;

const INDEX_BASE_URL: &str = "https://index.crates.io";
const DOCS_BASE_URL: &str = "https://docs.rs";
const CRATE_ARCHIVE_BASE_URL: &str = "https://static.crates.io/crates";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const OPTIONAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_INDEX_BYTES: u64 = 32 * 1024 * 1024;
const MAX_RUSTDOC_RESPONSE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_DEP_CACHE_ENTRIES: usize = 256;
const DEPS_FILE: &str = "deps.json";
const NO_DOCS_FILE: &str = "no-docs";

/// A crates.io package resolved to its canonical package name and concrete version.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResolvedCrate {
    /// Canonical package name from the crates.io sparse index.
    pub name: CrateName,
    /// Concrete resolved crate version.
    pub version: CrateVersion,
}

/// Direct dependency package and merged semver requirement selected for a re-export hop.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ResolvedDep {
    pub(crate) package: CrateName,
    pub(crate) req: VersionReq,
}

/// Outcome of resolving a re-exported crate ident against a parent crate's dependencies.
pub(crate) enum DepLookup {
    Resolved(ResolvedDep),
    NotADependency,
    FailedRecently,
    AttemptsExhausted,
    TransportFailed,
}

/// Whether hops may use the network or must stay offline after a transport failure.
#[derive(Clone, Copy)]
pub(crate) enum HopMode {
    Online,
    CacheOnly,
}

pub(crate) struct HopWalk {
    pub(crate) remaining: usize,
    pub(crate) mode: HopMode,
}

enum DepFailure {
    Transport,
    NoDocs(CacheSlot),
    Other,
}

enum Deps {
    Ready(Vec<ResolvedDep>),
    FailedRecently,
    TransportFailed,
}

enum SlotFile {
    Deps(Vec<u8>),
    NoDocs,
}

#[derive(Clone)]
enum CachedDeps {
    Pending(String),
    Cached(Vec<ResolvedDep>),
    Unavailable(Instant),
}

#[derive(Default)]
struct HopCache {
    deps: HashMap<ResolvedCrate, CachedDeps>,
    failed: HashMap<ResolvedDep, Instant>,
}

/// Fetched sparse index body paired with its canonical package name.
pub(crate) struct ResolvedIndex {
    pub(crate) name: CrateName,
    pub(crate) body: String,
}

/// Errors produced while resolving crate versions or fetching rustdoc JSON.
#[derive(Debug, Error)]
pub enum SourceError {
    /// Failed to build the HTTP client.
    #[error("failed to initialize HTTP client: {0}")]
    HttpClientInit(#[source] reqwest::Error),
    /// Network or transport failure talking to crates.io or docs.rs.
    #[error("HTTP request to `{url}` failed: {source}")]
    HttpRequest {
        /// Request URL.
        url: String,
        /// Underlying reqwest error.
        #[source]
        source: reqwest::Error,
    },
    /// Unexpected non-success HTTP status code.
    #[error("HTTP request to `{url}` returned status {status}")]
    HttpStatus {
        /// Request URL.
        url: String,
        /// Returned HTTP status code.
        status: StatusCode,
    },
    /// Response body exceeded the configured safety byte cap.
    #[error("HTTP response from `{url}` exceeded {limit_bytes} bytes")]
    ResponseTooLarge {
        /// Request URL.
        url: String,
        /// Configured byte ceiling.
        limit_bytes: u64,
    },
    /// Crate was not found in the crates.io sparse index.
    #[error("crate `{crate_name}` was not found on crates.io{}", not_found_hint(.crate_name))]
    CrateNotFound {
        /// Missing crate name.
        crate_name: CrateName,
    },
    /// No crate version matched the requested version spec.
    #[error("{}", format_version_err(.crate_name, .spec, "was not found", "no version of"))]
    VersionNotFound {
        /// Requested crate name.
        crate_name: CrateName,
        /// Unmatched version selector.
        spec: VersionSpec,
    },
    /// Every crate version matching the requested version spec is yanked.
    #[error("{}", format_version_err(.crate_name, .spec, "is yanked", "only yanked versions of"))]
    VersionYanked {
        /// Requested crate name.
        crate_name: CrateName,
        /// Yanked version selector.
        spec: VersionSpec,
    },
    /// docs.rs does not serve prebuilt rustdoc JSON for this crate version.
    #[error(
        "docs.rs has no prebuilt rustdoc JSON for `{crate_name}` {version} \
         (docs.rs serves rustdoc JSON for releases built since 2025-05-23, \
         or the docs.rs build may have failed); call `cache_crate` with \
         `{{\"source\": {{\"type\": \"registry\", \"crate\": \"{crate_name}\", \"version\": \"{version}\"}}}}` \
         to build this release locally, or ask for another version"
    )]
    DocsRsUnavailable {
        /// Requested crate name.
        crate_name: CrateName,
        /// Resolved crate version.
        version: CrateVersion,
    },
}

/// HTTP source backed by the crates.io sparse index and docs.rs rustdoc JSON endpoint.
#[derive(Clone)]
pub struct DocsRsClient {
    client: reqwest::Client,
    optional_client: reqwest::Client,
    endpoints: Endpoints,
    hops: Arc<StdMutex<HopCache>>,
    failure_ttl: Duration,
    index_check_interval: Duration,
}

/// Base URLs that a [`DocsRsClient`] fetches from, without trailing slashes.
#[derive(Debug, Clone)]
pub struct Endpoints {
    /// crates.io sparse index, such as `https://index.crates.io`.
    pub index: String,
    /// docs.rs, such as `https://docs.rs`.
    pub docs: String,
    /// `.crate` archive downloads, such as `https://static.crates.io/crates`.
    pub archive: String,
}

impl DocsRsClient {
    /// Creates a client pointing at `index.crates.io` and `docs.rs`.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError::HttpClientInit`] if the TLS/HTTP client cannot be built.
    pub fn new() -> Result<Self, SourceError> {
        Self::with_endpoints(Endpoints {
            index: INDEX_BASE_URL.to_owned(),
            docs: DOCS_BASE_URL.to_owned(),
            archive: CRATE_ARCHIVE_BASE_URL.to_owned(),
        })
    }

    /// Creates a client that fetches from custom [`Endpoints`].
    ///
    /// # Errors
    ///
    /// Returns [`SourceError::HttpClientInit`] if the TLS/HTTP client cannot be built.
    pub fn with_endpoints(endpoints: Endpoints) -> Result<Self, SourceError> {
        let user_agent = format!(
            "{}/{} (+{})",
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION"),
            env!("CARGO_PKG_REPOSITORY")
        );
        let build = |connect| {
            reqwest::Client::builder()
                .user_agent(&user_agent)
                .connect_timeout(connect)
                .timeout(REQUEST_TIMEOUT)
                .build()
                .map_err(SourceError::HttpClientInit)
        };
        Ok(Self {
            client: build(CONNECT_TIMEOUT)?,
            optional_client: build(OPTIONAL_CONNECT_TIMEOUT)?,
            endpoints,
            hops: Arc::default(),
            failure_ttl: VERSION_RESOLUTION_TTL,
            index_check_interval: INDEX_CHECK_INTERVAL,
        })
    }

    /// Overrides how long failed re-export index/docs lookups are remembered (default 300s).
    #[must_use]
    pub fn with_failure_ttl(mut self, ttl: Duration) -> Self {
        self.failure_ttl = ttl;
        self
    }

    /// Overrides how often cached crates check crates.io for newer releases (default 24h).
    #[must_use]
    pub fn with_index_check_interval(mut self, interval: Duration) -> Self {
        self.index_check_interval = interval;
        self
    }

    /// Returns a clone sharing state that uses the shorter connect timeout for optional upgrades.
    pub(crate) fn optional(&self) -> Self {
        let mut copy = self.clone();
        copy.client = self.optional_client.clone();
        copy
    }

    /// Returns the `.crate` archive download URL for `(name, version)`.
    pub(crate) fn crate_archive_url(&self, name: &CrateName, version: &CrateVersion) -> String {
        format!("{}/{name}/{name}-{version}.crate", self.endpoints.archive)
    }

    /// Returns the underlying configured HTTP client for registry archive downloads.
    pub(crate) fn http_client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Resolves `(name, spec)` into a canonical [`ResolvedCrate`], probing all `-` and `_` on 404.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError`] if the sparse-index request fails or no version matches.
    pub async fn resolve_crate(
        &self,
        name: &CrateName,
        spec: &VersionSpec,
    ) -> Result<ResolvedCrate, SourceError> {
        let index = self.fetch_sparse_index(name).await?;
        self.resolve_index(index, spec)
    }

    /// Resolves `(name, spec)` from a fresh stored index for `Latest`/`Req`, or fetches directly
    /// for `Exact`. Refetches once if a stored body returns not-found/yanked. Ignores offline.
    pub(crate) async fn resolve_crate_daily(
        &self,
        cache: &DocsCache,
        name: &CrateName,
        spec: &VersionSpec,
    ) -> Result<ResolvedCrate, SourceError> {
        let dir = match spec {
            VersionSpec::Exact(_) => None,
            VersionSpec::Latest | VersionSpec::Req(_) => find_package_cache_dir(cache.root(), name),
        };
        if let Some(d) = &dir
            && let Some(body) = cache.stored_index(d, self.index_check_interval).await
        {
            let name = canonical_name_from_index(&body, d);
            if let Ok(resolved) = self.resolve_index(ResolvedIndex { name, body }, spec) {
                return Ok(resolved);
            }
        }
        let index = self.fetch_sparse_index(name).await?;
        if !matches!(spec, VersionSpec::Exact(_)) {
            let store_dir = dir.as_ref().unwrap_or(&index.name);
            cache.store_index(store_dir, &index.body).await;
        }
        self.resolve_index(index, spec)
    }

    /// Returns a newer matching release than `cached` from the daily index when an upgrade is due.
    pub(crate) async fn newer_than_cached(
        &self,
        cache: &DocsCache,
        cached: &ResolvedCrate,
        spec: &VersionSpec,
    ) -> Option<ResolvedCrate> {
        if cache.is_offline(self.failure_ttl) {
            return None;
        }
        let index = match cache
            .stored_index(&cached.name, self.index_check_interval)
            .await
        {
            Some(body) => ResolvedIndex {
                name: canonical_name_from_index(&body, &cached.name),
                body,
            },
            None => match self.optional().fetch_sparse_index(&cached.name).await {
                Ok(index) => {
                    cache.store_index(&cached.name, &index.body).await;
                    index
                }
                Err(err) => {
                    tracing::debug!("daily index check {}: {err}", cached.name);
                    cache.mark_offline().await;
                    let until = Instant::now() + self.failure_ttl;
                    self.put_deps(cached.clone(), CachedDeps::Unavailable(until));
                    return None;
                }
            },
        };
        let version = resolve_from_index_lines(&index.body, spec, &index.name).ok()?;
        if version <= cached.version {
            return None;
        }
        let slot = CacheSlot::registry(cached.name.clone(), version.clone());
        let no_docs = cache.slot_dir(&slot).join(NO_DOCS_FILE);
        if marker_remaining_ttl(&no_docs, self.failure_ttl).is_some() {
            return None;
        }
        if let Some(raw) = find_index_line(&index.body, &version) {
            let (name, version) = (cached.name.clone(), version.clone());
            self.put_deps(
                ResolvedCrate { name, version },
                CachedDeps::Pending(raw.to_owned()),
            );
        }
        let name = index.name;
        Some(ResolvedCrate { name, version })
    }

    /// Marks the cache offline on transport outages or writes `no-docs` on other upgrade failures.
    pub(crate) async fn note_upgrade_failure(
        &self,
        cache: &DocsCache,
        slot: &CacheSlot,
        err: Option<&SourceError>,
    ) {
        match err.map(classify_source_error) {
            Some(DepFailure::Transport) => cache.mark_offline().await,
            Some(DepFailure::NoDocs(_) | DepFailure::Other) | None => {
                write_slot_file(cache, slot, SlotFile::NoDocs).await;
            }
        }
    }

    fn resolve_index(
        &self,
        index: ResolvedIndex,
        spec: &VersionSpec,
    ) -> Result<ResolvedCrate, SourceError> {
        let version = resolve_from_index_lines(&index.body, spec, &index.name)?;
        let name = index.name;
        let resolved = ResolvedCrate { name, version };
        if let Some(raw) = find_index_line(&index.body, &resolved.version) {
            self.put_deps(resolved.clone(), CachedDeps::Pending(raw.to_owned()));
        }
        Ok(resolved)
    }

    /// Resolves a re-exported crate ident against `parent`'s cached or sparse-index dependencies.
    pub(crate) async fn resolve_dep(
        &self,
        cache: &DocsCache,
        p: &ResolvedCrate,
        ident: &str,
        walk: &mut HopWalk,
    ) -> DepLookup {
        if walk.remaining == 0 {
            return DepLookup::AttemptsExhausted;
        }
        let want = match (!is_stdlib_crate(ident)).then(|| ident.parse::<CrateName>()) {
            Some(Ok(w)) => w,
            Some(Err(_)) | None => return DepLookup::NotADependency,
        };
        let deps = match self.load_deps(cache, p, walk).await {
            Deps::Ready(deps) => deps,
            Deps::FailedRecently => return DepLookup::FailedRecently,
            Deps::TransportFailed => return DepLookup::TransportFailed,
        };
        let Some(dep) = deps.into_iter().find(|x| x.package.same_package(&want)) else {
            return DepLookup::NotADependency;
        };
        match walk.mode {
            HopMode::Online if self.is_dep_failed(cache, &dep).await => DepLookup::FailedRecently,
            HopMode::Online => DepLookup::Resolved(dep),
            HopMode::CacheOnly => {
                let spec = VersionSpec::Req(dep.req.clone());
                let docs = CachedDocs::Readable;
                match cache.find_cached_crate(&dep.package, &spec, docs).await {
                    Ok(Some(_)) => DepLookup::Resolved(dep),
                    Ok(None) => DepLookup::FailedRecently,
                    Err(err) => {
                        tracing::debug!("cache check {}: {err}", dep.package);
                        DepLookup::FailedRecently
                    }
                }
            }
        }
    }

    async fn load_deps(&self, cache: &DocsCache, p: &ResolvedCrate, walk: &mut HopWalk) -> Deps {
        let cached = self.hop_cache().deps.get(p).cloned();
        match cached {
            Some(CachedDeps::Cached(deps)) => return Deps::Ready(deps),
            Some(CachedDeps::Pending(raw)) => return self.save_deps(cache, p, Some(raw)).await,
            Some(CachedDeps::Unavailable(_)) | None => {}
        }
        let slot = CacheSlot::registry(p.name.clone(), p.version.clone());
        let path = cache.slot_dir(&slot).join(DEPS_FILE);
        if let Ok(Ok(raw)) =
            tokio::task::spawn_blocking(move || std::fs::read_to_string(&path)).await
            && let Some(deps) = parse_deps_line(&raw)
        {
            self.put_deps(p.clone(), CachedDeps::Cached(deps.clone()));
            return Deps::Ready(deps);
        }
        if matches!(cached, Some(CachedDeps::Unavailable(u)) if Instant::now() < u) {
            return Deps::FailedRecently;
        }
        match walk.mode {
            HopMode::Online => self.fetch_deps(cache, p, walk).await,
            HopMode::CacheOnly => Deps::FailedRecently,
        }
    }

    async fn fetch_deps(&self, cache: &DocsCache, p: &ResolvedCrate, walk: &mut HopWalk) -> Deps {
        walk.remaining -= 1;
        match self.fetch_sparse_index(&p.name).await {
            Ok(index) => {
                let raw = find_index_line(&index.body, &p.version).map(str::to_owned);
                self.save_deps(cache, p, raw).await
            }
            Err(err) => {
                tracing::debug!("index {} {}: {err}", p.name, p.version);
                let until = Instant::now() + self.failure_ttl;
                self.put_deps(p.clone(), CachedDeps::Unavailable(until));
                match classify_source_error(&err) {
                    DepFailure::Transport => Deps::TransportFailed,
                    DepFailure::NoDocs(_) | DepFailure::Other => Deps::FailedRecently,
                }
            }
        }
    }

    async fn save_deps(&self, cache: &DocsCache, p: &ResolvedCrate, raw: Option<String>) -> Deps {
        if let Some(raw) = raw
            && let Some(deps) = parse_deps_line(&raw)
        {
            let slot = CacheSlot::registry(p.name.clone(), p.version.clone());
            write_slot_file(cache, &slot, SlotFile::Deps(raw.into_bytes())).await;
            self.put_deps(p.clone(), CachedDeps::Cached(deps.clone()));
            return Deps::Ready(deps);
        }
        let until = Instant::now() + self.failure_ttl;
        self.put_deps(p.clone(), CachedDeps::Unavailable(until));
        Deps::FailedRecently
    }

    async fn is_dep_failed(&self, cache: &DocsCache, dep: &ResolvedDep) -> bool {
        {
            let c = &mut self.hop_cache().failed;
            c.retain(|_, until| *until > Instant::now());
            if c.contains_key(dep) {
                return true;
            }
        }
        let root = cache.root().to_path_buf();
        let (pkg, req, ttl) = (dep.package.clone(), dep.req.clone(), self.failure_ttl);
        if let Ok(Some(rem)) = tokio::task::spawn_blocking(move || {
            let dir_name = find_package_cache_dir(&root, &pkg)?;
            let dir = root.join("crates").join(dir_name.as_str());
            let mut newest: Option<Version> = None;
            for e in std::fs::read_dir(&dir).ok()?.flatten() {
                if let Some(v) = e.file_name().to_str().and_then(|s| Version::parse(s).ok())
                    && req.matches(&v)
                {
                    if CachedDocs::Any.is_cached_in(&e.path()) {
                        return None;
                    }
                    newest = newest.max(Some(v));
                }
            }
            let p = dir.join(newest?.to_string()).join(NO_DOCS_FILE);
            marker_remaining_ttl(&p, ttl)
        })
        .await
        {
            let until = Instant::now() + rem;
            put_bounded(&mut self.hop_cache().failed, dep.clone(), until);
            return true;
        }
        false
    }

    pub(crate) async fn record_failure(
        &self,
        cache: &DocsCache,
        dep: ResolvedDep,
        err: Option<&SourceError>,
    ) -> HopMode {
        let until = Instant::now() + self.failure_ttl;
        put_bounded(&mut self.hop_cache().failed, dep, until);
        match err.map(classify_source_error) {
            Some(DepFailure::Transport) => HopMode::CacheOnly,
            Some(DepFailure::NoDocs(slot)) => {
                write_slot_file(cache, &slot, SlotFile::NoDocs).await;
                HopMode::Online
            }
            Some(DepFailure::Other) | None => HopMode::Online,
        }
    }

    fn put_deps(&self, key: ResolvedCrate, val: CachedDeps) {
        put_bounded(&mut self.hop_cache().deps, key, val);
    }

    fn hop_cache(&self) -> std::sync::MutexGuard<'_, HopCache> {
        self.hops.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Fetches the sparse index file for `name`, probing as given, all `-`, then all `_` on 404.
    pub(crate) async fn fetch_sparse_index(
        &self,
        name: &CrateName,
    ) -> Result<ResolvedIndex, SourceError> {
        for candidate in name.index_spelling_candidates() {
            let url = format!("{}/{}", self.endpoints.index, candidate.sparse_index_path());
            let on_status = |status| {
                (status == StatusCode::NOT_FOUND).then(|| SourceError::CrateNotFound {
                    crate_name: candidate.clone(),
                })
            };
            match self.get_bytes(url, MAX_INDEX_BYTES, on_status).await {
                Ok(bytes) => {
                    let body = String::from_utf8_lossy(&bytes).into_owned();
                    let name = canonical_name_from_index(&body, &candidate);
                    return Ok(ResolvedIndex { name, body });
                }
                Err(SourceError::CrateNotFound { crate_name: _ }) => {}
                Err(err) => return Err(err),
            }
        }
        Err(SourceError::CrateNotFound {
            crate_name: name.clone(),
        })
    }

    /// Downloads raw (possibly zstd-compressed) rustdoc JSON bytes for `(name, version)`.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError`] if the docs.rs request fails or docs.rs serves no JSON.
    pub async fn fetch_rustdoc_json(
        &self,
        name: &CrateName,
        version: &CrateVersion,
    ) -> Result<Vec<u8>, SourceError> {
        let url = format!("{}/crate/{name}/{version}/json", self.endpoints.docs);
        self.get_bytes(url, MAX_RUSTDOC_RESPONSE_BYTES, |status| {
            matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE).then(|| {
                SourceError::DocsRsUnavailable {
                    crate_name: name.clone(),
                    version: version.clone(),
                }
            })
        })
        .await
    }

    async fn get_bytes(
        &self,
        url: String,
        max_bytes: u64,
        on_status: impl FnOnce(StatusCode) -> Option<SourceError>,
    ) -> Result<Vec<u8>, SourceError> {
        tracing::debug!("GET {url}");
        let mut resp =
            self.client
                .get(&url)
                .send()
                .await
                .map_err(|source| SourceError::HttpRequest {
                    url: url.clone(),
                    source,
                })?;
        let status = resp.status();
        if let Some(err) = on_status(status) {
            return Err(err);
        }
        if !status.is_success() {
            return Err(SourceError::HttpStatus { url, status });
        }
        if resp.content_length().is_some_and(|n| n > max_bytes) {
            return Err(SourceError::ResponseTooLarge {
                url,
                limit_bytes: max_bytes,
            });
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|source| SourceError::HttpRequest {
                url: url.clone(),
                source,
            })?
        {
            if (buf.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
                return Err(SourceError::ResponseTooLarge {
                    url,
                    limit_bytes: max_bytes,
                });
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum DepKind {
    #[default]
    Normal,
    Dev,
    Build,
    #[serde(other)]
    Other,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RegistryDep {
    name: String,
    package: Option<String>,
    req: String,
    kind: Option<DepKind>,
}

#[derive(Deserialize)]
struct SparseIndexEntry {
    name: Option<String>,
    vers: String,
    #[serde(default)]
    yanked: bool,
    cksum: Option<String>,
    #[serde(default)]
    deps: Vec<RegistryDep>,
}

/// Returns `true` when `body`'s first and last non-empty lines parse as sparse-index entries.
pub(crate) fn has_valid_index_entry(body: &str) -> bool {
    let parses = |l: &str| {
        serde_json::from_str::<SparseIndexEntry>(l).is_ok_and(|e| Version::parse(&e.vers).is_ok())
    };
    let mut lines = body.lines().filter(|l| !l.trim().is_empty());
    lines.next().is_some_and(parses) && lines.next_back().is_none_or(parses)
}

/// Extracts the canonical package name from sparse index lines, falling back to `matched`
/// if no valid matching `name` field is present.
fn canonical_name_from_index(body: &str, matched: &CrateName) -> CrateName {
    body.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<SparseIndexEntry>(l).ok())
        .filter_map(|e| e.name?.parse::<CrateName>().ok())
        .find(|parsed| parsed.same_package(matched))
        .unwrap_or_else(|| matched.clone())
}

fn find_index_line<'a>(body: &'a str, version: &CrateVersion) -> Option<&'a str> {
    let target = version.to_string();
    body.lines()
        .find(|l| serde_json::from_str::<SparseIndexEntry>(l).is_ok_and(|e| e.vers == target))
}

pub(crate) fn parse_checksum_from_index(
    body: &str,
    crate_name: &CrateName,
    version: &CrateVersion,
) -> Result<String, SourceError> {
    find_index_line(body, version)
        .and_then(|l| serde_json::from_str::<SparseIndexEntry>(l).ok())
        .and_then(|e| e.cksum)
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| SourceError::VersionNotFound {
            crate_name: crate_name.clone(),
            spec: VersionSpec::Exact(version.as_semver().clone()),
        })
}

/// Resolves `spec` against newline-delimited crates.io sparse index JSON records.
pub(crate) fn resolve_from_index_lines(
    body: &str,
    spec: &VersionSpec,
    crate_name: &CrateName,
) -> Result<CrateVersion, SourceError> {
    let (mut available, mut yanked) = (Vec::new(), Vec::new());
    for entry in body
        .lines()
        .filter_map(|line| serde_json::from_str::<SparseIndexEntry>(line).ok())
    {
        if let Ok(ver) = Version::parse(&entry.vers) {
            (if entry.yanked {
                &mut yanked
            } else {
                &mut available
            })
            .push(ver);
        }
    }
    if let Some(found) = spec.select(&available) {
        return Ok(found);
    }
    let (crate_name, spec) = (crate_name.clone(), spec.clone());
    if spec.select(&yanked).is_some() {
        Err(SourceError::VersionYanked { crate_name, spec })
    } else {
        Err(SourceError::VersionNotFound { crate_name, spec })
    }
}

fn format_version_err(name: &CrateName, spec: &VersionSpec, exact: &str, multi: &str) -> String {
    match spec {
        VersionSpec::Exact(_) => format!("version `{spec}` of `{name}` {exact} on crates.io"),
        VersionSpec::Latest | VersionSpec::Req(_) => {
            format!("{multi} `{name}` matching `{spec}` on crates.io")
        }
    }
}

fn parse_deps_line(line: &str) -> Option<Vec<ResolvedDep>> {
    let entry: SparseIndexEntry = serde_json::from_str(line).ok()?;
    let mut deps: Vec<ResolvedDep> = Vec::new();
    for d in entry.deps {
        match d.kind.unwrap_or_default() {
            DepKind::Normal => {}
            DepKind::Dev | DepKind::Build | DepKind::Other => continue,
        }
        let raw_pkg = d.package.as_deref().unwrap_or(&d.name);
        if let Ok(package) = raw_pkg.parse::<CrateName>()
            && let Ok(req) = VersionReq::parse(&d.req)
        {
            if let Some(prev) = deps.iter_mut().find(|e| e.package.same_package(&package)) {
                for comp in req.comparators {
                    if !prev.req.comparators.contains(&comp) {
                        prev.req.comparators.push(comp);
                    }
                }
            } else {
                deps.push(ResolvedDep { package, req });
            }
        }
    }
    Some(deps)
}

fn classify_source_error(err: &SourceError) -> DepFailure {
    use SourceError as E;
    match err {
        E::HttpRequest { url: _, source: _ } => DepFailure::Transport,
        E::DocsRsUnavailable {
            crate_name: n,
            version: v,
        } => DepFailure::NoDocs(CacheSlot::registry(n.clone(), v.clone())),
        E::HttpClientInit(_) | E::HttpStatus { url: _, status: _ } => DepFailure::Other,
        E::ResponseTooLarge {
            url: _,
            limit_bytes: _,
        } => DepFailure::Other,
        E::CrateNotFound { crate_name: _ }
        | E::VersionNotFound {
            crate_name: _,
            spec: _,
        }
        | E::VersionYanked {
            crate_name: _,
            spec: _,
        } => DepFailure::Other,
    }
}

fn put_bounded<K: Eq + Hash, V>(map: &mut HashMap<K, V>, key: K, val: V) {
    if map.len() >= MAX_DEP_CACHE_ENTRIES {
        map.clear();
    }
    map.insert(key, val);
}

async fn write_slot_file(cache: &DocsCache, slot: &CacheSlot, file: SlotFile) {
    let dir = cache.slot_dir(slot);
    match cache.try_lock_slot(slot).await {
        Err(err) => tracing::debug!("lock {}: {err}", dir.display()),
        Ok(None) => tracing::debug!("slot busy, skipped write in {}", dir.display()),
        Ok(Some(_lock)) => {
            let _ = tokio::task::spawn_blocking(move || {
                let res = match file {
                    SlotFile::Deps(b) if dir.is_dir() => write_atomic(&dir.join(DEPS_FILE), &b),
                    SlotFile::Deps(_) => return,
                    SlotFile::NoDocs => write_atomic(&dir.join(NO_DOCS_FILE), &[]),
                };
                if let Err(err) = res {
                    tracing::debug!("write sidecar in {}: {err}", dir.display());
                }
            })
            .await;
        }
    }
}

fn is_stdlib_crate(raw: &str) -> bool {
    matches!(raw, "std" | "core" | "alloc" | "proc_macro" | "test")
}

/// Says where to look next for a crate name that the sparse index does not know.
fn not_found_hint(name: &CrateName) -> &'static str {
    let raw = name.as_str();
    if is_stdlib_crate(raw) {
        return "; the standard library is not on crates.io, and this server does not serve it";
    }
    match raw.bytes().filter(|&b| b == b'-' || b == b'_').count() {
        0 => "",
        1 => "; checked `-` and `_` spellings",
        _ => {
            "; checked `-` and `_` spellings; \
             pass the exact package name from Cargo.toml if it mixes `-` and `_`"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_INDEX: &str = r#"{"vers":"1.0.218","yanked":false}
{"vers":"1.0.219","yanked":false}
{"vers":"1.0.220","yanked":true}
{"vers":"1.1.0-alpha.1","yanked":false}
"#;

    #[test]
    fn missing_crate_reports_checked_spellings_and_explains_std() {
        let message = |name: &str| {
            SourceError::CrateNotFound {
                crate_name: name.parse().unwrap(),
            }
            .to_string()
        };
        for (name, other) in [("tower_http", "tower-http"), ("serde-json", "serde_json")] {
            let msg = message(name);
            assert!(msg.contains(name) && msg.contains("not found"), "{msg}");
            assert!(
                msg.contains("checked") && msg.contains("`-`") && msg.contains("`_`"),
                "{msg}"
            );
            assert!(!msg.contains(&format!("try `{other}`")), "{msg}");
            assert!(!msg.contains("Cargo.toml"), "{msg}");
        }
        let mixed_hint = message("ra_ap_rustc_lexer");
        assert!(
            mixed_hint.contains("ra_ap_rustc_lexer") && mixed_hint.contains("Cargo.toml"),
            "{mixed_hint}"
        );
        let std_msg = message("std");
        assert!(std_msg.contains("standard library"), "{std_msg}");
        assert_eq!(message("gone"), "crate `gone` was not found on crates.io");
    }

    #[test]
    fn resolves_latest_skipping_yanked_and_prerelease() {
        let name: CrateName = "serde".parse().unwrap();
        let resolved = resolve_from_index_lines(SAMPLE_INDEX, &VersionSpec::Latest, &name).unwrap();
        assert_eq!(resolved.to_string(), "1.0.219");
    }

    #[test]
    fn resolves_semver_requirement() {
        let name: CrateName = "serde".parse().unwrap();
        let spec: VersionSpec = "<1.0.219".parse().unwrap();
        let resolved = resolve_from_index_lines(SAMPLE_INDEX, &spec, &name).unwrap();
        assert_eq!(resolved.to_string(), "1.0.218");
    }

    #[test]
    fn resolves_exact_and_rejects_missing_version() {
        let name: CrateName = "serde".parse().unwrap();
        let ok_spec: VersionSpec = "1.0.219".parse().unwrap();
        assert_eq!(
            resolve_from_index_lines(SAMPLE_INDEX, &ok_spec, &name)
                .unwrap()
                .to_string(),
            "1.0.219"
        );
        let missing: VersionSpec = "9.9.9".parse().unwrap();
        let miss_err = resolve_from_index_lines(SAMPLE_INDEX, &missing, &name).unwrap_err();
        assert!(matches!(
            miss_err,
            SourceError::VersionNotFound {
                crate_name: _,
                spec: _,
            }
        ));
        assert!(miss_err.to_string().contains("was not found"), "{miss_err}");

        let yanked: VersionSpec = "1.0.220".parse().unwrap();
        let yank_err = resolve_from_index_lines(SAMPLE_INDEX, &yanked, &name).unwrap_err();
        assert!(matches!(
            yank_err,
            SourceError::VersionYanked {
                crate_name: _,
                spec: _,
            }
        ));
        assert!(yank_err.to_string().contains("is yanked"), "{yank_err}");

        let yanked_req: VersionSpec = "=1.0.220".parse().unwrap();
        let req_err = resolve_from_index_lines(SAMPLE_INDEX, &yanked_req, &name).unwrap_err();
        assert!(req_err.to_string().contains("yanked"), "got: {req_err}");
    }

    #[test]
    fn falls_back_to_prerelease_when_no_stable_exists() {
        let name: CrateName = "demo".parse().unwrap();
        let index = r#"{"vers":"0.1.0-rc.1","yanked":false}"#;
        let resolved = resolve_from_index_lines(index, &VersionSpec::Latest, &name).unwrap();
        assert_eq!(resolved.to_string(), "0.1.0-rc.1");
    }

    #[test]
    fn parses_checksum_from_sparse_index_lines() {
        let name: CrateName = "serde".parse().unwrap();
        let ver = CrateVersion::new("1.0.219".parse().unwrap());
        let expected = "a".repeat(64);
        let index = format!(
            "{{\"vers\":\"1.0.218\",\"cksum\":\"{}\",\"yanked\":false}}\n{{\"vers\":\"1.0.219\",\"cksum\":\"{expected}\",\"yanked\":false}}\n",
            "b".repeat(64)
        );
        assert_eq!(
            parse_checksum_from_index(&index, &name, &ver).unwrap(),
            expected
        );
        let missing = CrateVersion::new("9.9.9".parse().unwrap());
        assert!(parse_checksum_from_index(&index, &name, &missing).is_err());
    }
}
