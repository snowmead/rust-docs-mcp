//! Unified crate source loading (`Registry`, `Git`, `Path`), safe `.crate` extraction,
//! `git` CLI cloning, local nightly `cargo rustdoc` builds, and feature variants.

use crate::cache::{
    CacheError, CacheSlot, CachedDocs, DocsCache, io_err, short_sha256_hex, write_atomic,
};
use crate::docs_rs::{DocsRsClient, SourceError};
use crate::domain::{CrateName, CrateVersion, DomainError, VersionSpec};
use core::mem::DropGuard;
use flate2::read::GzDecoder;
use semver::{BuildMetadata, Version};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tar::{Archive, EntryType};
use thiserror::Error;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

/// Compressed `.crate` download cap (128 MiB).
pub const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
/// Decompressed `.crate` extraction cap (512 MiB).
pub const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum number of entries permitted in a `.crate` archive.
pub const MAX_ARCHIVE_ENTRIES: usize = 100_000;
/// Overall wall-clock deadline covering all strategies and members in [`load`].
pub const LOAD_DEADLINE: Duration = Duration::from_secs(1800);

const TOOLCHAIN_ENV_VAR: &str = "RUST_DOCS_MCP_TOOLCHAIN";
const GIT_TIMEOUT: Duration = Duration::from_secs(300);
const RUSTDOC_TIMEOUT: Duration = Duration::from_secs(900);
const MAX_FINGERPRINT_FILES: usize = 50_000;
const MAX_FINGERPRINT_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FINGERPRINT_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
/// Shortest hex prefix of a cache slot name that may select a cached Git commit.
const MIN_REV_PREFIX_LEN: usize = 4;
const LIB_KINDS: &[&str] = &["lib", "proc-macro", "rlib", "dylib", "cdylib", "staticlib"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceFingerprint {
    full: String,
    without_lock: String,
}

#[derive(Debug, Clone, Copy)]
enum CacheFreshness<'a> {
    Immutable,
    Fingerprint(&'a SourceFingerprint),
    AlwaysRebuild,
}

/// Validated crate source matched in [`load`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Crates.io crate (docs.rs JSON first, local nightly fallback).
    Registry {
        /// Validated crate name.
        name: CrateName,
        /// Version selector.
        version: VersionSpec,
    },
    /// Git repository cloned shallowly via `git --depth 1`.
    Git {
        /// Validated repository URL.
        url: GitUrl,
        /// Optional branch, tag, or commit revision.
        reference: GitRef,
        /// Optional crate name override.
        name: Option<CrateName>,
    },
    /// Local crate or Cargo workspace on disk.
    Path {
        /// Directory or `Cargo.toml` path.
        path: PathBuf,
        /// Optional crate name override.
        name: Option<CrateName>,
    },
}

/// Validated Git repository URL safe to pass to `git`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitUrl {
    value: String,
}

impl GitUrl {
    /// Validates a Git repository URL (`https://`, `ssh://`, or scp-style `user@host:path`).
    ///
    /// # Errors
    ///
    /// Returns [`SourceLoadError::Invalid`] if empty, unsafe, or using a disallowed scheme/host.
    pub fn parse(raw: &str) -> Result<Self, SourceLoadError> {
        let t = raw.trim();
        let bad = || SourceLoadError::Invalid(format!("invalid git URL `{raw}`"));
        if !safe_git_arg(t) || t.contains("::") {
            return Err(bad());
        }
        let ok = if let Some(rest) = t.strip_prefix("https://") {
            valid_https_rest(rest)
        } else if let Some(rest) = t.strip_prefix("ssh://") {
            valid_ssh_rest(rest)
        } else {
            !t.contains("://") && valid_scp_url(t)
        };
        if !ok {
            return Err(bad());
        }
        Ok(Self {
            value: t.to_owned(),
        })
    }

    /// Returns the URL slice.
    pub fn as_str(&self) -> &str {
        &self.value
    }

    pub(crate) fn is_github_https(&self) -> bool {
        self.value
            .strip_prefix("https://")
            .and_then(|rest| rest.split_once('/'))
            .is_some_and(|(host, path)| !path.is_empty() && host.eq_ignore_ascii_case("github.com"))
    }
}

fn valid_host_port(authority: &str) -> bool {
    if authority.is_empty() || authority.contains(['@', '?', '#', '\\']) {
        return false;
    }
    let host = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return false;
        };
        if ipv6.is_empty() || (!tail.is_empty() && !valid_port_suffix(tail)) {
            return false;
        }
        ipv6
    } else if let Some((h, port)) = authority.split_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        h
    } else {
        authority
    };
    !host.is_empty() && !host.starts_with('-')
}

fn valid_port_suffix(tail: &str) -> bool {
    tail.strip_prefix(':')
        .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn valid_https_rest(rest: &str) -> bool {
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    !path.is_empty() && valid_host_port(authority)
}

fn valid_ssh_rest(rest: &str) -> bool {
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    if path.is_empty() {
        return false;
    }
    let host_port = match authority.split_once('@') {
        Some((user, hp)) => {
            if user.is_empty() || user.starts_with('-') || user.contains(':') {
                return false;
            }
            hp
        }
        None => authority,
    };
    valid_host_port(host_port)
}

fn valid_scp_url(raw: &str) -> bool {
    let Some((user, after_at)) = raw.split_once('@') else {
        return false;
    };
    if user.is_empty() || user.starts_with('-') || user.contains([':', '/']) {
        return false;
    }
    let Some((host, path)) = after_at.split_once(':') else {
        return false;
    };
    !host.is_empty()
        && !host.starts_with('-')
        && !host.contains(['/', '@', ':'])
        && !path.is_empty()
        && !path.starts_with('-')
}

/// Optional Git ref selector (at most one of branch, tag, or rev).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRef {
    /// Default HEAD branch.
    Default,
    /// Named branch.
    Branch(String),
    /// Named tag.
    Tag(String),
    /// Specific commit hash or refspec.
    Rev(String),
}

impl GitRef {
    /// Validates optional branch/tag/rev inputs (at most one may be set).
    ///
    /// # Errors
    ///
    /// Returns [`SourceLoadError::Invalid`] on conflicting or unsafe ref names.
    pub fn from_parts(
        branch: Option<String>,
        tag: Option<String>,
        rev: Option<String>,
    ) -> Result<Self, SourceLoadError> {
        let check = |raw: String| -> Result<String, SourceLoadError> {
            let t = raw.trim();
            if !safe_git_arg(t) || t.contains("..") {
                return Err(SourceLoadError::Invalid(format!("invalid git ref `{raw}`")));
            }
            Ok(t.to_owned())
        };
        match (branch, tag, rev) {
            (None, None, None) => Ok(Self::Default),
            (Some(b), None, None) => Ok(Self::Branch(check(b)?)),
            (None, Some(t), None) => Ok(Self::Tag(check(t)?)),
            (None, None, Some(r)) => Ok(Self::Rev(check(r)?)),
            _ => Err(SourceLoadError::Invalid(
                "specify at most one of `branch`, `tag`, or `rev`".into(),
            )),
        }
    }

    /// Human-readable ref label.
    pub fn label(&self) -> String {
        match self {
            Self::Default => "HEAD".into(),
            Self::Branch(b) => format!("branch:{b}"),
            Self::Tag(t) => format!("tag:{t}"),
            Self::Rev(r) => format!("rev:{r}"),
        }
    }
}

fn safe_git_arg(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Normalized Cargo feature selection participating in cache variant keys.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum FeatureOptions {
    /// Automatic fallback: `--all-features`, then default, then `--no-default-features`.
    #[default]
    Auto,
    /// Enable all features (`--all-features`).
    All,
    /// Explicit feature list with explicit default-feature toggle.
    Selected {
        /// Sorted, deduplicated feature names.
        features: Vec<String>,
        /// Whether `--no-default-features` is passed.
        no_default_features: bool,
    },
}

impl FeatureOptions {
    /// Validates and normalizes caller feature flags (`contract.md` §1).
    ///
    /// # Errors
    ///
    /// Returns [`SourceLoadError::Invalid`] on conflicting flags or invalid feature names.
    pub fn new(
        features: Option<Vec<String>>,
        no_default_features: Option<bool>,
        all_features: Option<bool>,
    ) -> Result<Self, SourceLoadError> {
        if all_features == Some(true) {
            if features.is_some() || no_default_features == Some(true) {
                return Err(SourceLoadError::Invalid(
                    "`all_features = true` cannot combine with `features` or `no_default_features = true`".into(),
                ));
            }
            return Ok(Self::All);
        }
        if features.is_none() && no_default_features.is_none() && all_features.is_none() {
            return Ok(Self::Auto);
        }
        let disable_defaults = no_default_features.unwrap_or(features.is_some());
        let mut parsed: Vec<String> = features
            .unwrap_or_default()
            .into_iter()
            .flat_map(|s| {
                s.split([',', ' '])
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect();
        if parsed
            .iter()
            .any(|f| f.starts_with('-') || f.chars().any(char::is_control))
        {
            return Err(SourceLoadError::Invalid("invalid feature name".into()));
        }
        parsed.sort();
        parsed.dedup();
        Ok(Self::Selected {
            features: parsed,
            no_default_features: disable_defaults,
        })
    }

    /// Ordered strategies tried during local rustdoc builds.
    pub fn strategies(&self) -> Vec<Self> {
        if *self == Self::Auto {
            return vec![
                Self::All,
                Self::Selected {
                    features: Vec::new(),
                    no_default_features: false,
                },
                Self::Selected {
                    features: Vec::new(),
                    no_default_features: true,
                },
            ];
        }
        vec![self.clone()]
    }

    fn cargo_args(&self) -> Vec<String> {
        match self {
            Self::Auto => Vec::new(),
            Self::All => vec!["--all-features".into()],
            Self::Selected {
                features,
                no_default_features,
            } => {
                let mut args = Vec::new();
                if *no_default_features {
                    args.push("--no-default-features".into());
                }
                if !features.is_empty() {
                    args.extend(["--features".into(), features.join(",")]);
                }
                args
            }
        }
    }

    /// Cache variant directory key (`None` for the canonical [`Self::Auto`] slot).
    ///
    /// # Errors
    ///
    /// Returns [`SourceLoadError::Json`] if serializing the variant key fails.
    pub fn variant_key(&self) -> Result<Option<String>, SourceLoadError> {
        if *self == Self::Auto {
            return Ok(None);
        }
        let raw = serde_json::to_vec(self)?;
        Ok(Some(format!("v1-{}", short_sha256_hex(&raw, 8))))
    }
}

impl fmt::Display for FeatureOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::All => f.write_str("all-features"),
            Self::Selected {
                features,
                no_default_features,
            } => match (features.is_empty(), *no_default_features) {
                (true, false) => f.write_str("default"),
                (true, true) => f.write_str("no-default-features"),
                (false, false) => write!(f, "default+{}", features.join(",")),
                (false, true) => write!(f, "{}", features.join(",")),
            },
        }
    }
}

/// Channel carrying progress status messages.
pub type ProgressSender = UnboundedSender<String>;

/// Options controlling [`load`].
#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    /// Requested Cargo feature variant.
    pub features: FeatureOptions,
    /// Optional workspace member filter.
    pub members: Option<Vec<String>>,
    /// Bypass cached entries and re-fetch/rebuild.
    pub force: bool,
    /// Optional override for the overall load deadline (defaults to [`LOAD_DEADLINE`]).
    pub deadline: Option<Duration>,
}

impl LoadOptions {
    /// Returns the effective overall deadline for a load operation.
    pub fn effective_deadline(&self) -> Duration {
        self.deadline.unwrap_or(LOAD_DEADLINE)
    }
}

/// Source provenance persisted in `source.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceOrigin {
    /// Prebuilt docs.rs rustdoc JSON.
    DocsRs,
    /// Local Cargo registry directory read in place.
    CargoRegistry {
        /// Path inside `$CARGO_HOME/registry/src`.
        path: PathBuf,
    },
    /// `.crate` archive extracted safely into the cache.
    CrateArchive,
    /// Shallow Git clone.
    Git {
        /// Repository URL.
        url: String,
        /// Requested ref label.
        reference: String,
        /// Short commit hash.
        commit: String,
        /// Full commit object id; absent in `source.json` files written before it was recorded.
        #[serde(default)]
        full_commit: Option<String>,
    },
    /// Local path read in place.
    LocalPath {
        /// Canonical crate or workspace root path.
        path: PathBuf,
    },
}

impl fmt::Display for SourceOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DocsRs => f.write_str("docs.rs"),
            Self::CargoRegistry { path: _ } => f.write_str("cargo-registry"),
            Self::CrateArchive => f.write_str("crate-archive"),
            Self::Git {
                url: _,
                reference,
                commit,
                full_commit: _,
            } => write!(f, "git ({reference} @ {commit})"),
            Self::LocalPath { path } => write!(f, "path ({})", path.display()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CrateMetadata {
    #[serde(default)]
    pub crate_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    pub origin: SourceOrigin,
    pub source_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_members: Vec<String>,
}

impl CrateMetadata {
    /// Returns the Cargo package name built into a single-package slot, preferring
    /// `package_name` (unaffected by `crate` overrides) over `crate_name`.
    pub(crate) fn recorded_package_name(&self) -> Option<&str> {
        self.package_name.as_deref().or(self.crate_name.as_deref())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct VariantMetadata {
    pub requested: FeatureOptions,
    pub effective: FeatureOptions,
    pub toolchain: Option<String>,
    #[serde(default)]
    pub source_fingerprint: Option<String>,
}

/// Result of loading a crate or workspace via [`load`].
#[derive(Debug, Clone)]
pub struct LoadedCrate {
    /// Cached crate or workspace name.
    pub crate_name: CrateName,
    /// Resolved version.
    pub version: CrateVersion,
    /// Source provenance.
    pub origin: SourceOrigin,
    /// Source directory on disk when available.
    pub source_path: Option<PathBuf>,
    /// Cached root or workspace member entries.
    pub entries: Vec<LoadedEntry>,
    /// `true` if every requested entry came from cache without fetching or building.
    pub from_cache: bool,
}

/// One cached variant entry returned inside [`LoadedCrate`].
#[derive(Debug, Clone)]
pub struct LoadedEntry {
    /// Workspace member name (`None` for single-package crates).
    pub member: Option<String>,
    /// Effective Cargo features built.
    pub effective_features: FeatureOptions,
    /// Nightly toolchain used (`None` for docs.rs prebuilt JSON).
    pub toolchain: Option<String>,
    /// Rustdoc JSON format version.
    pub format_version: u32,
    /// Path to persisted `docs.json`.
    pub json_path: PathBuf,
}

/// Errors returned while loading crates from any [`Source`].
#[derive(Debug, Error)]
pub enum SourceLoadError {
    /// Invalid domain identifier.
    #[error(transparent)]
    Domain(#[from] DomainError),
    /// crates.io or docs.rs error.
    #[error(transparent)]
    DocsRs(#[from] SourceError),
    /// Cache error.
    #[error(transparent)]
    Cache(#[from] CacheError),
    /// HTTP transport failure downloading a `.crate` archive.
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// JSON metadata error.
    #[error("JSON metadata error: {0}")]
    Json(#[from] serde_json::Error),
    /// Invalid caller input or missing manifest/member/artifact.
    #[error("{0}")]
    Invalid(String),
    /// `.crate` archive exceeded compressed or decompressed byte cap.
    #[error("crate archive exceeded safety limit of {0} bytes")]
    ArchiveTooLarge(u64),
    /// `.crate` archive exceeded entry-count cap.
    #[error("crate archive exceeded safety limit of {0} entries")]
    TooManyArchiveEntries(usize),
    /// `.crate` archive contained a symlink, traversal component, or disallowed entry type.
    #[error("rejected unsafe archive entry `{path}`: {reason}")]
    UnsafeArchive {
        /// Offending archive entry path.
        path: PathBuf,
        /// Rejection reason.
        reason: String,
    },
    /// External command (`git`, `cargo`) failed or timed out.
    #[error("{0}")]
    Command(String),
    /// External command failed to spawn or wait due to an OS I/O error.
    #[error("{program} failed to run: {source}")]
    CommandIo {
        /// Program name.
        program: &'static str,
        /// Underlying OS I/O error.
        #[source]
        source: io::Error,
    },
    /// No nightly toolchain available for local rustdoc builds.
    #[error(
        "no nightly Rust toolchain found (install with `rustup toolchain install nightly` or set `RUST_DOCS_MCP_TOOLCHAIN`)"
    )]
    NoNightly,
    /// Target crate has no library target.
    #[error("crate `{0}` has no library target (binary-only crates cannot produce rustdoc JSON)")]
    BinaryOnly(String),
}

impl SourceLoadError {
    fn unsafe_entry(path: impl Into<PathBuf>, reason: impl Into<String>) -> Self {
        Self::UnsafeArchive {
            path: path.into(),
            reason: reason.into(),
        }
    }
}

fn emit_progress(progress: Option<&ProgressSender>, msg: String) {
    if let Some(tx) = progress {
        let _ = tx.send(msg);
    }
}

/// Loads and caches rustdoc JSON from any [`Source`] (`Registry`, `Git`, or `Path`).
///
/// # Errors
///
/// Returns [`SourceLoadError`] if fetching, safe extraction, local compilation, or caching fails.
pub async fn load(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    source: &Source,
    options: &LoadOptions,
    progress: Option<&ProgressSender>,
) -> Result<LoadedCrate, SourceLoadError> {
    let deadline = options.effective_deadline();
    tokio::time::timeout(
        deadline,
        load_inner(cache, docs_rs, source, options, progress),
    )
    .await
    .map_err(|_| {
        SourceLoadError::Command(format!(
            "crate load timed out after {}s",
            deadline.as_secs()
        ))
    })?
}

async fn load_inner(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    source: &Source,
    options: &LoadOptions,
    progress: Option<&ProgressSender>,
) -> Result<LoadedCrate, SourceLoadError> {
    match source {
        Source::Registry {
            name,
            version: spec,
        } => {
            let resolved = if options.force {
                docs_rs.resolve_crate(name, spec).await?
            } else {
                cache
                    .resolve_crate(name, spec, || async {
                        docs_rs
                            .resolve_crate(name, spec)
                            .await
                            .map_err(SourceLoadError::from)
                    })
                    .await?
            };
            let name = &resolved.name;
            let ver = resolved.version;
            let slot = CacheSlot::registry(name.clone(), ver.clone());
            let _slot_lock = cache.lock_slot(&slot).await?;
            if let Some(entry) =
                warm_entry(cache, &slot, None, options, CacheFreshness::Immutable).await?
            {
                let meta = read_json::<CrateMetadata>(&cache.slot_dir(&slot).join("source.json"));
                let origin = meta
                    .as_ref()
                    .map_or(SourceOrigin::DocsRs, |m| m.origin.clone());
                return Ok(loaded_crate(
                    name,
                    &ver,
                    origin,
                    meta.and_then(|m| m.source_path),
                    vec![entry],
                    true,
                ));
            }
            if options.features == FeatureOptions::Auto {
                emit_progress(
                    progress,
                    format!("Downloading docs.rs JSON for {name} {ver}"),
                );
                let mut docs_fetch = docs_rs.fetch_rustdoc_json(name, &ver).await;
                let mut canonical_pkg = name.clone();
                // A legacy pre-canonical slot holding only a feature variant can miss docs.rs
                // under its on-disk spelling; retry once with the canonical sparse-index name.
                if matches!(
                    docs_fetch,
                    Err(SourceError::DocsRsUnavailable {
                        crate_name: _,
                        version: _,
                    })
                ) && !options.force
                    && let Ok(index) = docs_rs.fetch_sparse_index(name).await
                    && index.name != *name
                {
                    canonical_pkg = index.name;
                    docs_fetch = docs_rs.fetch_rustdoc_json(&canonical_pkg, &ver).await;
                }
                match docs_fetch {
                    Ok(raw) => {
                        emit_progress(progress, format!("Indexing docs.rs JSON for {name} {ver}"));
                        let entry = store_entry(
                            cache,
                            &slot,
                            None,
                            options,
                            raw,
                            FeatureOptions::Auto,
                            None,
                            None,
                        )
                        .await?;
                        let src = find_cargo_registry_source(&canonical_pkg, &ver);
                        write_meta(
                            cache,
                            &slot,
                            &CrateMetadata {
                                crate_name: Some(name.as_str().to_owned()),
                                package_name: Some(canonical_pkg.as_str().to_owned()),
                                version: Some(ver.to_string()),
                                origin: SourceOrigin::DocsRs,
                                source_path: src.clone(),
                                workspace_members: Vec::new(),
                            },
                        )?;
                        return Ok(loaded_crate(
                            name,
                            &ver,
                            SourceOrigin::DocsRs,
                            src,
                            vec![entry],
                            false,
                        ));
                    }
                    Err(SourceError::DocsRsUnavailable {
                        crate_name: _,
                        version: _,
                    }) => {}
                    Err(err) => return Err(SourceLoadError::DocsRs(err)),
                }
            }
            emit_progress(progress, format!("Locating source for {name} {ver}"));
            let (origin, persistent, build_dir, _tmp) = if let Some(reg) =
                find_cargo_registry_source(name, &ver)
            {
                let tmp = tempfile::tempdir().map_err(io_err(&env::temp_dir()))?;
                copy_tree(&reg, tmp.path(), &[]).map_err(io_err(&reg))?;
                let bp = tmp.path().to_path_buf();
                (
                    SourceOrigin::CargoRegistry { path: reg.clone() },
                    reg,
                    bp,
                    Some(tmp),
                )
            } else {
                let cached =
                    ensure_registry_source_locked(cache, docs_rs, &slot, name, &ver, options.force)
                        .await?;
                (SourceOrigin::CrateArchive, cached.clone(), cached, None)
            };
            let ws = inspect_manifest(&build_dir).await?;
            build_workspace(
                cache,
                &slot,
                name,
                &ver,
                origin,
                Some(persistent),
                &ws,
                options,
                CacheFreshness::Immutable,
                progress,
            )
            .await
        }
        Source::Git {
            url,
            reference,
            name: name_override,
        } => {
            emit_progress(
                progress,
                format!("Cloning {} ({})", url.as_str(), reference.label()),
            );
            let token = url.is_github_https().then(|| {
                ["GITHUB_TOKEN", "GIT_TOKEN"]
                    .into_iter()
                    .find_map(|v| env::var(v).ok().filter(|s| !s.trim().is_empty()))
            });
            let (staged, fetched) = clone_git_staging(
                url,
                reference,
                &cache.root().join("staging"),
                token.flatten().as_deref(),
            )
            .await?;
            let commit = fetched.short;
            let slot = CacheSlot::git(url.as_str(), commit.clone());
            let _slot_lock = cache.lock_slot(&slot).await?;
            // Slots are named by a 12-character prefix. A slot that records another full commit
            // is a collision; one that records none may hold another commit's tree and docs, so
            // it starts over from the fresh clone.
            let recorded = read_json::<CrateMetadata>(&cache.slot_dir(&slot).join("source.json"))
                .and_then(|m| match m.origin {
                    SourceOrigin::Git {
                        url: _,
                        reference: _,
                        commit: _,
                        full_commit,
                    } => full_commit,
                    SourceOrigin::DocsRs
                    | SourceOrigin::CargoRegistry { path: _ }
                    | SourceOrigin::CrateArchive
                    | SourceOrigin::LocalPath { path: _ } => None,
                });
            match &recorded {
                Some(cached) if *cached != fetched.full => {
                    return Err(SourceLoadError::Invalid(format!(
                        "git commit `{}` shares cache slot `{commit}` with cached commit `{cached}`; remove the cached source first",
                        fetched.full
                    )));
                }
                Some(_) => {}
                None => {
                    let slot_dir = cache.slot_dir(&slot);
                    match fs::remove_dir_all(&slot_dir) {
                        Ok(()) => {}
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => return Err(io_err(&slot_dir)(err).into()),
                    }
                    cache.evict_slot(&slot).await;
                }
            }
            let src_dir = cache.slot_dir(&slot).join("source");
            commit_staged_dir(staged, &src_dir, options.force)?;
            let ws = inspect_manifest(&src_dir).await?;
            let name = resolve_crate_name(name_override.as_ref(), &ws, url.as_str())?;
            let base = ws
                .root_package
                .as_ref()
                .map_or_else(|| Version::new(0, 0, 0), CargoPackage::semver);
            let ver = CrateVersion::new(with_build(base, &format!("git.{commit}")));
            let origin = SourceOrigin::Git {
                url: url.as_str().into(),
                reference: reference.label(),
                commit: commit.clone(),
                full_commit: Some(fetched.full),
            };
            // Record the commit before building, so a retry after a failed, timed-out, or
            // cancelled build keeps the members it already built.
            if recorded.is_none() {
                let package_name = ws
                    .root_package
                    .as_ref()
                    .filter(|_| ws.targeted_member || ws.packages.len() == 1)
                    .map(|p| p.name.clone());
                write_meta(
                    cache,
                    &slot,
                    &CrateMetadata {
                        crate_name: Some(name.as_str().to_owned()),
                        package_name,
                        version: Some(ver.to_string()),
                        origin: origin.clone(),
                        source_path: Some(src_dir.clone()),
                        workspace_members: ws_member_names(&ws),
                    },
                )?;
            }
            let loaded = build_workspace(
                cache,
                &slot,
                &name,
                &ver,
                origin,
                Some(src_dir),
                &ws,
                options,
                CacheFreshness::Immutable,
                progress,
            )
            .await?;
            drop(_slot_lock);
            if let CacheSlot::Git {
                url_hash,
                commit: _,
            } = &slot
            {
                record_git_ref(cache, url_hash, &reference.label(), &commit).await?;
            }
            Ok(loaded)
        }
        Source::Path {
            path,
            name: name_override,
        } => {
            if !path.exists() {
                return Err(SourceLoadError::Invalid(format!(
                    "path `{}` does not exist",
                    path.display()
                )));
            }
            let canon = fs::canonicalize(path).map_err(io_err(path))?;
            let canon_dir = canonical_dir(&canon);
            let slot = CacheSlot::path(&canon_dir);
            let _slot_lock = cache.lock_slot(&slot).await?;
            emit_progress(
                progress,
                format!("Inspecting local crate at {}", canon.display()),
            );
            let ws = inspect_manifest(&canon).await?;
            let hint = canon_dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("local-crate");
            let name = resolve_crate_name(name_override.as_ref(), &ws, hint)?;
            let ver = CrateVersion::new(match &ws.root_package {
                Some(root) => root.semver(),
                None => with_build(Version::new(0, 0, 0), "workspace"),
            });
            let ws_root = ws.workspace_root.clone();
            let fp = tokio::task::spawn_blocking(move || fingerprint_source_tree(&ws_root))
                .await
                .map_err(CacheError::from)??;
            let freshness = match fp.as_ref() {
                Some(fp) => CacheFreshness::Fingerprint(fp),
                None => CacheFreshness::AlwaysRebuild,
            };
            let origin = SourceOrigin::LocalPath { path: canon_dir };
            build_workspace(
                cache,
                &slot,
                &name,
                &ver,
                origin,
                Some(ws.workspace_root.clone()),
                &ws,
                options,
                freshness,
                progress,
            )
            .await
        }
    }
}

/// Resolves `$CARGO_HOME` (or `~/.cargo`).
pub(crate) fn cargo_home_dir() -> Option<PathBuf> {
    env::var_os("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| etcetera::home_dir().ok().map(|h| h.join(".cargo")))
}

/// Returns candidate unpacked crate directories under `<cargo_home>/registry/src/<crates.io-index>`.
pub(crate) fn cargo_registry_source_dirs_in(
    cargo_home: &Path,
    name: &CrateName,
    version: &CrateVersion,
) -> Vec<PathBuf> {
    let target = format!("{name}-{version}");
    fs::read_dir(cargo_home.join("registry").join("src"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_type().ok().is_some_and(|ft| ft.is_dir())
                && e.file_name().to_str().is_some_and(|d| {
                    d.starts_with("index.crates.io-") || d == "github.com-1ecc6299db9ec823"
                })
        })
        .map(|e| e.path().join(&target))
        .collect()
}

/// Looks up an unpacked crate in `$CARGO_HOME/registry/src` (in place, no copy).
pub fn find_cargo_registry_source(name: &CrateName, version: &CrateVersion) -> Option<PathBuf> {
    find_cargo_registry_source_in(&cargo_home_dir()?, name, version)
}

/// Looks up `<cargo_home>/registry/src/<crates.io-index>/<name>-<version>/Cargo.toml`.
pub fn find_cargo_registry_source_in(
    cargo_home: &Path,
    name: &CrateName,
    version: &CrateVersion,
) -> Option<PathBuf> {
    cargo_registry_source_dirs_in(cargo_home, name, version)
        .into_iter()
        .find(|c| c.join("Cargo.toml").is_file())
}

/// Safely extracts a `.crate` (`.tar.gz`) into `dest`: regular files and directories
/// only, strictly [`Component::Normal`] paths under one root, no preserved permissions,
/// bounded by `max_bytes`, staged in a sibling temp dir then atomically renamed.
///
/// # Errors
///
/// Returns [`SourceLoadError`] on unsafe archive entries, size overflow, or I/O failure.
pub fn extract_crate_tar_gz(
    tar_gz: &[u8],
    dest: &Path,
    max_bytes: u64,
) -> Result<(), SourceLoadError> {
    extract_crate_tar_gz_with_limits(tar_gz, dest, max_bytes, MAX_ARCHIVE_ENTRIES)
}

fn extract_crate_tar_gz_with_limits(
    tar_gz: &[u8],
    dest: &Path,
    max_bytes: u64,
    max_entries: usize,
) -> Result<(), SourceLoadError> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(io_err(parent))?;
    let staging = tempfile::tempdir_in(parent).map_err(io_err(parent))?;
    // Cap raw decompressed bytes read from gzip so header/padding bombs cannot OOM or spin.
    let stream_cap = max_bytes
        .saturating_add((max_entries as u64).saturating_mul(1024))
        .saturating_add(4096);
    let mut archive = Archive::new(GzDecoder::new(tar_gz).take(stream_cap));
    let (mut top_dir, mut written, mut count) = (None::<PathBuf>, 0u64, 0usize);

    let mut io_failure: Option<SourceLoadError> = None;
    {
        let entries = archive.entries().map_err(io_err(dest))?;
        for entry_res in entries {
            let entry = match entry_res {
                Ok(entry) => entry,
                Err(err) => {
                    io_failure = Some(io_err(dest)(err).into());
                    break;
                }
            };
            count += 1;
            if count > max_entries {
                return Err(SourceLoadError::TooManyArchiveEntries(max_entries));
            }
            let kind = entry.header().entry_type();
            let raw = entry.path().map_err(io_err(dest))?.into_owned();
            if !matches!(kind, EntryType::Regular | EntryType::Directory) {
                return Err(SourceLoadError::unsafe_entry(
                    raw,
                    format!("disallowed `{kind:?}`"),
                ));
            }
            let rel = strip_normal_path(&raw, &mut top_dir)?;
            let out_path = staging.path().join(&rel);
            if kind == EntryType::Directory {
                if !rel.as_os_str().is_empty() {
                    fs::create_dir_all(&out_path).map_err(io_err(&out_path))?;
                }
                continue;
            }
            if rel.as_os_str().is_empty() {
                return Err(SourceLoadError::unsafe_entry(raw, "file at archive root"));
            }
            if let Some(p) = out_path.parent() {
                fs::create_dir_all(p).map_err(io_err(p))?;
            }
            let rem = max_bytes.saturating_sub(written);
            let mut out = File::create(&out_path).map_err(io_err(&out_path))?;
            let copied = match io::copy(&mut entry.take(rem.saturating_add(1)), &mut out) {
                Ok(n) => n,
                Err(err) => {
                    io_failure = Some(io_err(&out_path)(err).into());
                    break;
                }
            };
            if copied > rem {
                return Err(SourceLoadError::ArchiveTooLarge(max_bytes));
            }
            written = written.saturating_add(copied);
        }
    }
    if let Some(err) = io_failure {
        if archive.into_inner().limit() == 0 {
            return Err(SourceLoadError::ArchiveTooLarge(max_bytes));
        }
        return Err(err);
    }
    commit_staged_dir(staging, dest, true)
}

fn strip_normal_path(raw: &Path, top: &mut Option<PathBuf>) -> Result<PathBuf, SourceLoadError> {
    let mut parts = Vec::new();
    for c in raw.components() {
        match c {
            Component::Normal(seg) => parts.push(seg),
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(SourceLoadError::unsafe_entry(
                    raw,
                    format!("disallowed `{c:?}`"),
                ));
            }
        }
    }
    let Some((first, rest)) = parts.split_first() else {
        return Err(SourceLoadError::unsafe_entry(raw, "empty path"));
    };
    let root = PathBuf::from(first);
    if top.get_or_insert_with(|| root.clone()) != &root {
        return Err(SourceLoadError::unsafe_entry(raw, "escapes archive root"));
    }
    Ok(rest.iter().collect())
}

fn verify_sha256_hex(bytes: &[u8], expected_hex: &str) -> Result<(), SourceLoadError> {
    let actual = short_sha256_hex(bytes, 32);
    let expected = expected_hex.trim().to_ascii_lowercase();
    if actual != expected {
        return Err(SourceLoadError::Invalid(format!(
            "crate archive checksum mismatch (expected {expected}, got {actual})"
        )));
    }
    Ok(())
}

/// Downloads a registry crate's `.crate` archive into its slot's `source/` unless a source
/// root that the reader uses already exists in the cache or `$CARGO_HOME`.
///
/// # Errors
///
/// Returns [`SourceLoadError`] if the download, checksum check, or extraction fails.
pub(crate) async fn fetch_registry_source_if_missing(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    name: &CrateName,
    version: &CrateVersion,
) -> Result<(), SourceLoadError> {
    let slot = CacheSlot::registry(name.clone(), version.clone());
    let roots = crate::source::candidate_source_roots(cache.root(), name, version);
    // Check before locking so reads never wait behind a long build of the same slot.
    let present = tokio::task::spawn_blocking(move || roots.iter().any(|root| root.is_dir()))
        .await
        .map_err(CacheError::from)?;
    if present {
        return Ok(());
    }
    let _slot_lock = cache.lock_slot(&slot).await?;
    ensure_registry_source_locked(cache, docs_rs, &slot, name, version, false)
        .await
        .map(drop)
}

async fn ensure_registry_source_locked(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    slot: &CacheSlot,
    name: &CrateName,
    version: &CrateVersion,
    force: bool,
) -> Result<PathBuf, SourceLoadError> {
    let cached = cache.slot_dir(slot).join("source");
    if !force && cached.join("Cargo.toml").is_file() {
        return Ok(cached);
    }
    let resolved = docs_rs.fetch_crate_checksum(name, version).await?;
    let bytes = download_crate_archive(docs_rs, &resolved.name, version).await?;
    verify_sha256_hex(&bytes, &resolved.cksum)?;
    let dest = cached.clone();
    tokio::task::spawn_blocking(move || extract_crate_tar_gz(&bytes, &dest, MAX_EXTRACTED_BYTES))
        .await
        .map_err(CacheError::from)??;
    Ok(cached)
}

async fn download_crate_archive(
    docs_rs: &DocsRsClient,
    name: &CrateName,
    version: &CrateVersion,
) -> Result<Vec<u8>, SourceLoadError> {
    let url = docs_rs.crate_archive_url(name, version);
    let mut resp = docs_rs.http_client().get(&url).send().await?;
    if !resp.status().is_success() {
        return Err(SourceLoadError::Invalid(format!(
            "downloading `{url}` returned HTTP {}",
            resp.status()
        )));
    }
    if resp.content_length().is_some_and(|n| n > MAX_ARCHIVE_BYTES) {
        return Err(SourceLoadError::ArchiveTooLarge(MAX_ARCHIVE_BYTES));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if (buf.len() as u64).saturating_add(chunk.len() as u64) > MAX_ARCHIVE_BYTES {
            return Err(SourceLoadError::ArchiveTooLarge(MAX_ARCHIVE_BYTES));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// A fetched Git commit: its 12-character cache slot name and its full object id.
struct FetchedCommit {
    short: String,
    full: String,
}

async fn clone_git_staging(
    url: &GitUrl,
    reference: &GitRef,
    staging_parent: &Path,
    token: Option<&str>,
) -> Result<(tempfile::TempDir, FetchedCommit), SourceLoadError> {
    fs::create_dir_all(staging_parent).map_err(io_err(staging_parent))?;
    let staging = tempfile::tempdir_in(staging_parent).map_err(io_err(staging_parent))?;
    let gh_token = token
        .filter(|t| !t.trim().is_empty())
        .filter(|_| url.is_github_https());
    let dest = staging.path();

    match reference {
        GitRef::Default | GitRef::Branch(_) | GitRef::Tag(_) => {
            let mut args: Vec<&OsStr> = vec![
                OsStr::new("clone"),
                OsStr::new("--depth"),
                OsStr::new("1"),
                OsStr::new("--single-branch"),
            ];
            if let GitRef::Branch(name) | GitRef::Tag(name) = reference {
                args.extend([OsStr::new("--branch"), OsStr::new(name.as_str())]);
            }
            args.extend([OsStr::new("--"), OsStr::new(url.as_str()), dest.as_os_str()]);
            run_git(&args, None, gh_token).await?;
        }
        GitRef::Rev(rev) => {
            run_git(
                &[OsStr::new("init"), OsStr::new("--quiet"), dest.as_os_str()],
                None,
                None,
            )
            .await?;
            run_git(
                &["fetch", "--depth", "1", "--", url.as_str(), rev],
                Some(dest),
                gh_token,
            )
            .await?;
            run_git(
                &["checkout", "--quiet", "--detach", "FETCH_HEAD"],
                Some(dest),
                None,
            )
            .await?;
        }
    }
    let short = run_git(&["rev-parse", "--short=12", "HEAD"], Some(dest), None)
        .await?
        .trim()
        .to_owned();
    let full = run_git(&["rev-parse", "HEAD"], Some(dest), None)
        .await?
        .trim()
        .to_owned();
    if short.is_empty() || full.is_empty() {
        return Err(SourceLoadError::Command(
            "git rev-parse returned empty hash".into(),
        ));
    }
    Ok((staging, FetchedCommit { short, full }))
}

const GITHUB_CRED_HELPER: &str = "!f() { test \"$1\" = get && printf 'username=x-access-token\\npassword=%s\\n' \"$RUST_DOCS_MCP_GIT_TOKEN\"; }; f";

fn build_git_command(
    args: &[impl AsRef<OsStr>],
    cwd: Option<&Path>,
    github_token: Option<&str>,
) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "https:ssh")
        .env("GIT_PROTOCOL_FROM_USER", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1");
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    if let Some(token) = github_token {
        cmd.env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "credential.https://github.com.helper")
            .env("GIT_CONFIG_VALUE_0", "")
            .env("GIT_CONFIG_KEY_1", "credential.https://github.com.helper")
            .env("GIT_CONFIG_VALUE_1", GITHUB_CRED_HELPER)
            .env("RUST_DOCS_MCP_GIT_TOKEN", token);
    }
    cmd
}

async fn run_git(
    args: &[impl AsRef<OsStr>],
    cwd: Option<&Path>,
    github_token: Option<&str>,
) -> Result<String, SourceLoadError> {
    let cmd = build_git_command(args, cwd, github_token);
    let out = run_cmd(cmd, GIT_TIMEOUT, "git").await?;
    if !out.status.success() {
        return Err(SourceLoadError::Command(format!(
            "git failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[derive(Debug, Clone)]
enum Toolchain {
    Rustup(String),
    Path,
}

impl Toolchain {
    fn as_str(&self) -> &str {
        match self {
            Self::Rustup(n) => n,
            Self::Path => "PATH",
        }
    }
    fn cmd(&self, prog: &str) -> Command {
        let mut c = match self {
            Self::Rustup(n) => {
                let mut c = Command::new("rustup");
                c.args(["run", n, prog]);
                c
            }
            Self::Path => Command::new(prog),
        };
        sanitize_cargo_env(&mut c);
        c
    }
}

pub(crate) fn sanitize_cargo_env(cmd: &mut Command) {
    cmd.env_remove("GITHUB_TOKEN")
        .env_remove("GIT_TOKEN")
        .env_remove("RUST_DOCS_MCP_GIT_TOKEN")
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS");
}

async fn discover_nightly() -> Result<Toolchain, SourceLoadError> {
    if let Ok(val) = env::var(TOOLCHAIN_ENV_VAR)
        && !val.trim().is_empty()
    {
        let tc = Toolchain::Rustup(val.trim().to_owned());
        return probe_nightly(&tc).await.then_some(tc).ok_or_else(|| {
            SourceLoadError::Invalid(format!(
                "toolchain `{}` is unavailable or not nightly",
                val.trim()
            ))
        });
    }
    let mut cmd = Command::new("rustup");
    cmd.args(["toolchain", "list"]);
    sanitize_cargo_env(&mut cmd);
    if let Ok(out) = run_cmd(cmd, Duration::from_secs(15), "rustup").await
        && out.status.success()
    {
        for name in rank_nightly_toolchains(&String::from_utf8_lossy(&out.stdout)) {
            let tc = Toolchain::Rustup(name);
            if probe_nightly(&tc).await {
                return Ok(tc);
            }
        }
    }
    probe_nightly(&Toolchain::Path)
        .await
        .then_some(Toolchain::Path)
        .ok_or(SourceLoadError::NoNightly)
}

fn rank_nightly_toolchains(list_output: &str) -> Vec<String> {
    let mut names: Vec<String> = list_output
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|n| n.starts_with("nightly"))
        .map(str::to_owned)
        .collect();
    names.sort_by(|a, b| {
        let dated = |s: &str| {
            s.strip_prefix("nightly-")
                .is_some_and(|r| r.as_bytes().first().is_some_and(u8::is_ascii_digit))
        };
        dated(a).cmp(&dated(b)).then_with(|| b.cmp(a))
    });
    names
}

async fn probe_nightly(tc: &Toolchain) -> bool {
    let mut cmd = tc.cmd("rustdoc");
    cmd.arg("--version");
    run_cmd(cmd, Duration::from_secs(15), "rustdoc")
        .await
        .is_ok_and(|o| {
            let s = String::from_utf8_lossy(&o.stdout);
            o.status.success() && (s.contains("nightly") || s.contains("-dev"))
        })
}

#[derive(Deserialize)]
struct WorkspaceMeta {
    workspace_root: PathBuf,
    workspace_members: Vec<String>,
    packages: Vec<CargoPackage>,
    #[serde(skip)]
    root_package: Option<CargoPackage>,
    #[serde(skip)]
    targeted_member: bool,
}

#[derive(Clone, Deserialize)]
struct CargoPackage {
    id: String,
    name: String,
    version: String,
    manifest_path: PathBuf,
    targets: Vec<CargoTarget>,
}

#[derive(Clone, Deserialize)]
struct CargoTarget {
    name: String,
    kind: Vec<String>,
}

impl CargoPackage {
    fn lib_target(&self) -> Option<&str> {
        self.targets
            .iter()
            .find(|t| t.kind.iter().any(|k| LIB_KINDS.contains(&k.as_str())))
            .map(|t| t.name.as_str())
    }
    fn semver(&self) -> Version {
        Version::parse(&self.version).unwrap_or_else(|_| Version::new(0, 0, 0))
    }
    fn matches(&self, root: &Path, norm: &str) -> bool {
        self.name == norm
            || fs::canonicalize(&self.manifest_path)
                .unwrap_or_else(|_| self.manifest_path.clone())
                .parent()
                .and_then(|d| d.strip_prefix(root).ok())
                .is_some_and(|p| p == Path::new(norm))
    }
}

async fn inspect_manifest(source_path: &Path) -> Result<WorkspaceMeta, SourceLoadError> {
    let manifest = if source_path.is_file() {
        source_path.to_path_buf()
    } else {
        source_path.join("Cargo.toml")
    };
    if !manifest.is_file() {
        return Err(SourceLoadError::Invalid(format!(
            "Cargo.toml not found at `{}`",
            manifest.display()
        )));
    }
    let mut cmd = Command::new("cargo");
    cmd.args([
        "metadata",
        "--no-deps",
        "--format-version",
        "1",
        "--manifest-path",
    ])
    .arg(&manifest)
    .env("CARGO_TERM_COLOR", "never");
    sanitize_cargo_env(&mut cmd);
    let out = run_cmd(cmd, Duration::from_secs(60), "cargo metadata").await?;
    if !out.status.success() {
        return Err(SourceLoadError::Command(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let mut meta: WorkspaceMeta = serde_json::from_slice(&out.stdout)?;
    let ids: HashSet<String> = meta.workspace_members.iter().cloned().collect();
    let canon_m = fs::canonicalize(&manifest).unwrap_or(manifest);
    meta.workspace_root = fs::canonicalize(&meta.workspace_root).unwrap_or(meta.workspace_root);
    meta.packages.retain(|p| ids.contains(&p.id));
    meta.packages.sort_by(|a, b| a.name.cmp(&b.name));
    meta.root_package = meta
        .packages
        .iter()
        .find(|p| {
            fs::canonicalize(&p.manifest_path).unwrap_or_else(|_| p.manifest_path.clone())
                == canon_m
        })
        .cloned();
    meta.targeted_member = meta.root_package.is_some()
        && canon_m
            .parent()
            .is_some_and(|dir| dir != meta.workspace_root);
    Ok(meta)
}

#[allow(clippy::too_many_arguments)]
async fn build_workspace(
    cache: &DocsCache,
    slot: &CacheSlot,
    name: &CrateName,
    ver: &CrateVersion,
    origin: SourceOrigin,
    source_path: Option<PathBuf>,
    ws: &WorkspaceMeta,
    options: &LoadOptions,
    freshness: CacheFreshness<'_>,
    progress: Option<&ProgressSender>,
) -> Result<LoadedCrate, SourceLoadError> {
    let is_ws = (!ws.targeted_member && (ws.root_package.is_none() || ws.packages.len() > 1))
        || options.members.is_some();
    let selected = select_members(ws, is_ws, options.members.as_deref())?;
    let (mut tc_opt, mut entries, mut from_cache) =
        (None::<Toolchain>, Vec::with_capacity(selected.len()), true);

    for pkg in &selected {
        let member = is_ws.then_some(pkg.name.as_str());
        if let Some(hit) = warm_entry(cache, slot, member, options, freshness).await? {
            entries.push(hit);
            continue;
        }
        from_cache = false;
        // A rebuilt mutable source may have a new manifest, so its overview metadata is stale.
        if !matches!(freshness, CacheFreshness::Immutable) {
            let stale = crate::overview::metadata_path(cache, slot, member);
            match fs::remove_file(&stale) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(io_err(&stale)(err).into()),
            }
        }
        let tc = match &tc_opt {
            Some(tc) => tc,
            None => tc_opt.insert(discover_nightly().await?),
        };
        emit_progress(
            progress,
            format!(
                "Building rustdoc JSON for {} ({})",
                pkg.name, options.features
            ),
        );
        let (raw, eff) = build_rustdoc_json(tc, &ws.workspace_root, pkg, &options.features).await?;
        let stored_fp = match freshness {
            CacheFreshness::Immutable | CacheFreshness::AlwaysRebuild => None,
            CacheFreshness::Fingerprint(pre) => {
                let ws_root = ws.workspace_root.clone();
                let post = tokio::task::spawn_blocking(move || fingerprint_source_tree(&ws_root))
                    .await
                    .map_err(CacheError::from)??;
                Some(stored_fingerprint(pre, post.as_ref()))
            }
        };
        emit_progress(progress, format!("Indexing rustdoc JSON for {}", pkg.name));
        entries.push(
            store_entry(
                cache,
                slot,
                member,
                options,
                raw,
                eff,
                Some(tc.as_str().into()),
                stored_fp,
            )
            .await?,
        );
    }
    if !from_cache || !cache.slot_dir(slot).join("source.json").is_file() {
        let package_name = ws
            .root_package
            .as_ref()
            .filter(|_| ws.targeted_member || ws.packages.len() == 1)
            .map(|p| p.name.clone());
        write_meta(
            cache,
            slot,
            &CrateMetadata {
                crate_name: Some(name.as_str().to_owned()),
                package_name,
                version: Some(ver.to_string()),
                origin: origin.clone(),
                source_path: source_path.clone(),
                workspace_members: ws_member_names(ws),
            },
        )?;
    }
    Ok(loaded_crate(
        name,
        ver,
        origin,
        source_path,
        entries,
        from_cache,
    ))
}

fn loaded_crate(
    name: &CrateName,
    ver: &CrateVersion,
    origin: SourceOrigin,
    source_path: Option<PathBuf>,
    entries: Vec<LoadedEntry>,
    from_cache: bool,
) -> LoadedCrate {
    LoadedCrate {
        crate_name: name.clone(),
        version: ver.clone(),
        origin,
        source_path,
        entries,
        from_cache,
    }
}

fn select_members(
    ws: &WorkspaceMeta,
    is_ws: bool,
    requested: Option<&[String]>,
) -> Result<Vec<CargoPackage>, SourceLoadError> {
    if let Some(names) = requested {
        if names.is_empty() {
            return Err(SourceLoadError::Invalid(
                "`members` must not be empty; omit it to build all library members".into(),
            ));
        }
        let mut out = Vec::new();
        for req in names {
            let norm = req.trim().trim_matches('/');
            let pkg = ws
                .packages
                .iter()
                .find(|p| p.matches(&ws.workspace_root, norm))
                .ok_or_else(|| {
                    let avail: Vec<_> = ws.packages.iter().map(|m| m.name.as_str()).collect();
                    SourceLoadError::Invalid(format!(
                        "workspace member `{req}` not found (available: {})",
                        avail.join(", ")
                    ))
                })?;
            if pkg.lib_target().is_none() {
                return Err(SourceLoadError::BinaryOnly(pkg.name.clone()));
            }
            if !out.iter().any(|e: &CargoPackage| e.name == pkg.name) {
                out.push(pkg.clone());
            }
        }
        return Ok(out);
    }
    if let Some(root) = &ws.root_package
        && !is_ws
    {
        return root
            .lib_target()
            .map(|_| vec![root.clone()])
            .ok_or_else(|| SourceLoadError::BinaryOnly(root.name.clone()));
    }
    let libs: Vec<_> = ws
        .packages
        .iter()
        .filter(|p| p.lib_target().is_some())
        .cloned()
        .collect();
    (!libs.is_empty()).then_some(libs).ok_or_else(|| {
        SourceLoadError::Invalid(format!(
            "workspace `{}` has no library members",
            ws.workspace_root.display()
        ))
    })
}

async fn build_rustdoc_json(
    tc: &Toolchain,
    workspace_root: &Path,
    pkg: &CargoPackage,
    features: &FeatureOptions,
) -> Result<(Vec<u8>, FeatureOptions), SourceLoadError> {
    let target_dir = tempfile::tempdir().map_err(io_err(&env::temp_dir()))?;
    let tail = ["--", "--output-format", "json", "-Z", "unstable-options"];
    let mut failures = Vec::new();

    for strategy in features.strategies() {
        let mut base = vec!["rustdoc".into(), "-p".into(), pkg.name.clone()];
        base.extend(strategy.cargo_args());
        let mut args = base.clone();
        args.extend(tail.iter().copied().map(str::to_owned));
        let mut out = run_rustdoc(tc, &args, workspace_root, target_dir.path()).await?;
        if !out.status.success()
            && String::from_utf8_lossy(&out.stderr)
                .contains("extra arguments to `rustdoc` can only be passed to one target")
        {
            base.push("--lib".into());
            base.extend(tail.iter().copied().map(str::to_owned));
            out = run_rustdoc(tc, &base, workspace_root, target_dir.path()).await?;
        }
        if out.status.success() {
            let lib = pkg.lib_target().unwrap_or(&pkg.name);
            let doc_dir = target_dir.path().join("doc");
            let expected = doc_dir.join(format!("{}.json", lib.replace('-', "_")));
            let json_path = if expected.is_file() {
                expected
            } else {
                fs::read_dir(&doc_dir)
                    .ok()
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .find(|p| p.extension().and_then(|s| s.to_str()) == Some("json") && p.is_file())
                    .ok_or_else(|| {
                        SourceLoadError::Invalid(format!("rustdoc JSON not found for `{lib}`"))
                    })?
            };
            return Ok((fs::read(&json_path).map_err(io_err(&json_path))?, strategy));
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("no library targets found") {
            return Err(SourceLoadError::BinaryOnly(pkg.name.clone()));
        }
        failures.push(format!("{strategy}: {}", stderr_tail(&stderr, 2000)));
    }
    Err(SourceLoadError::Command(format!(
        "local rustdoc build failed for `{}` with `{}`:\n{}",
        pkg.name,
        tc.as_str(),
        failures.join("\n---\n")
    )))
}

fn stderr_tail(stderr: &str, max_bytes: usize) -> &str {
    let t = stderr.trim();
    if t.len() <= max_bytes {
        return t;
    }
    let start = t.ceil_char_boundary(t.len() - max_bytes);
    &t[start..]
}

fn build_rustdoc_command(
    tc: &Toolchain,
    args: &[String],
    cwd: &Path,
    target_dir: &Path,
) -> Command {
    let mut cmd = tc.cmd("cargo");
    cmd.args(args)
        .env("CARGO_TERM_COLOR", "never")
        .env("CARGO_TARGET_DIR", target_dir)
        .current_dir(cwd);
    sanitize_cargo_env(&mut cmd);
    cmd
}

async fn run_rustdoc(
    tc: &Toolchain,
    args: &[String],
    cwd: &Path,
    target_dir: &Path,
) -> Result<Output, SourceLoadError> {
    let cmd = build_rustdoc_command(tc, args, cwd, target_dir);
    run_cmd(cmd, RUSTDOC_TIMEOUT, "cargo rustdoc").await
}

#[allow(clippy::too_many_arguments)]
async fn store_entry(
    cache: &DocsCache,
    slot: &CacheSlot,
    member: Option<&str>,
    options: &LoadOptions,
    raw: Vec<u8>,
    effective: FeatureOptions,
    toolchain: Option<String>,
    source_fingerprint: Option<String>,
) -> Result<LoadedEntry, SourceLoadError> {
    let vk = options.features.variant_key()?;
    let json_path = cache.slot_variant_json_path(slot, member, vk.as_deref());
    let krate = cache
        .get_or_load_slot::<SourceLoadError, _, _>(slot, member, vk.as_deref(), true, || async {
            Ok(raw)
        })
        .await?;
    let parent = json_path.parent().unwrap_or_else(|| Path::new("."));
    let vm = VariantMetadata {
        requested: options.features.clone(),
        effective: effective.clone(),
        toolchain: toolchain.clone(),
        source_fingerprint,
    };
    write_atomic(
        &parent.join("variant.json"),
        &serde_json::to_vec_pretty(&vm)?,
    )?;
    Ok(LoadedEntry {
        member: member.map(str::to_owned),
        effective_features: effective,
        toolchain,
        format_version: krate.format_version,
        json_path,
    })
}

async fn warm_entry(
    cache: &DocsCache,
    slot: &CacheSlot,
    member: Option<&str>,
    options: &LoadOptions,
    freshness: CacheFreshness<'_>,
) -> Result<Option<LoadedEntry>, SourceLoadError> {
    if options.force || matches!(freshness, CacheFreshness::AlwaysRebuild) {
        return Ok(None);
    }
    let vk = options.features.variant_key()?;
    let json_path = cache.slot_variant_json_path(slot, member, vk.as_deref());
    let Some(parent) = json_path.parent() else {
        return Ok(None);
    };
    let meta = read_json::<VariantMetadata>(&parent.join("variant.json"));
    if let CacheFreshness::Fingerprint(expected) = freshness
        && meta.as_ref().and_then(|m| m.source_fingerprint.as_deref())
            != Some(expected.full.as_str())
    {
        return Ok(None);
    }
    let Some(krate) = cache.get_cached_slot(slot, member, vk.as_deref()).await else {
        return Ok(None);
    };
    Ok(Some(LoadedEntry {
        member: member.map(str::to_owned),
        effective_features: meta
            .as_ref()
            .map_or_else(|| options.features.clone(), |m| m.effective.clone()),
        toolchain: meta.and_then(|m| m.toolchain),
        format_version: krate.format_version,
        json_path,
    }))
}

#[cfg(unix)]
fn kill_process_group(pid: Option<u32>) {
    if let Some(pgid) = pid.and_then(|p| libc::pid_t::try_from(p).ok())
        && pgid > 0
    {
        // SAFETY: `pgid` is the positive process-group leader created via `process_group(0)`
        // for a child that has not yet been reaped; `killpg` is async-signal-safe and ignores
        // `ESRCH` if the group already exited.
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }
}

pub(crate) async fn run_cmd(
    mut cmd: Command,
    timeout: Duration,
    program: &'static str,
) -> Result<Output, SourceLoadError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|source| SourceLoadError::CommandIo { program, source })?;
    // Declared after `child` so `killpg` runs before `child` is dropped/reaped on cancel or timeout.
    #[cfg(unix)]
    let pgid_guard = DropGuard::new(child.id(), kill_process_group);

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let wait_all = async {
        let read_stdout = async {
            let mut buf = Vec::new();
            if let Some(mut s) = stdout_pipe.take() {
                s.read_to_end(&mut buf).await?;
            }
            io::Result::Ok(buf)
        };
        let read_stderr = async {
            let mut buf = Vec::new();
            if let Some(mut s) = stderr_pipe.take() {
                s.read_to_end(&mut buf).await?;
            }
            io::Result::Ok(buf)
        };
        let (status, stdout, stderr) = tokio::try_join!(child.wait(), read_stdout, read_stderr)?;
        io::Result::Ok(Output {
            status,
            stdout,
            stderr,
        })
    };

    let output = tokio::time::timeout(timeout, wait_all)
        .await
        .map_err(|_| {
            SourceLoadError::Command(format!("{program} timed out after {}s", timeout.as_secs()))
        })?
        .map_err(|source| SourceLoadError::CommandIo { program, source })?;
    #[cfg(unix)]
    DropGuard::dismiss(pgid_guard);
    Ok(output)
}

fn commit_staged_dir(
    staged: tempfile::TempDir,
    dest: &Path,
    replace: bool,
) -> Result<(), SourceLoadError> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(io_err(parent))?;
    if dest.exists() && !replace {
        // Destination already exists and `force` is off: dropping `staged` cleans it up.
        return Ok(());
    }
    let staged_path = staged.keep();
    let guard = DropGuard::new(staged_path.clone(), |p| {
        let _ = fs::remove_dir_all(p);
    });
    if dest.exists() {
        // Move the previous directory aside under the caller's slot lock before swapping in `staged`.
        let aside_dir = tempfile::Builder::new()
            .prefix(".old-")
            .tempdir_in(parent)
            .map_err(io_err(parent))?;
        let aside = aside_dir.path().join("prev");
        fs::rename(dest, &aside).map_err(io_err(dest))?;
        if let Err(err) = fs::rename(&staged_path, dest) {
            let _ = fs::rename(&aside, dest);
            return Err(io_err(dest)(err).into());
        }
        DropGuard::dismiss(guard);
        return Ok(());
    }
    fs::rename(&staged_path, dest).map_err(io_err(dest))?;
    DropGuard::dismiss(guard);
    Ok(())
}

fn resolve_crate_name(
    override_name: Option<&CrateName>,
    ws: &WorkspaceMeta,
    hint: &str,
) -> Result<CrateName, SourceLoadError> {
    if let Some(name) = override_name {
        return Ok(name.clone());
    }
    if let Some(root) = &ws.root_package {
        return Ok(root.name.parse()?);
    }
    let raw = hint
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .rsplit(['/', ':'])
        .next()
        .unwrap_or("workspace");
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let t = cleaned.trim_matches(['-', '_']);
    let name = if t.is_empty() {
        "workspace".into()
    } else if !t.as_bytes()[0].is_ascii_alphabetic() {
        format!("crate-{t}")
    } else {
        t.to_owned()
    };
    Ok(name.parse()?)
}

fn with_build(mut ver: Version, meta: &str) -> Version {
    if let Ok(build) = BuildMetadata::new(meta) {
        ver.build = build;
    }
    ver
}

fn ws_member_names(ws: &WorkspaceMeta) -> Vec<String> {
    ws.packages.iter().map(|p| p.name.clone()).collect()
}

/// Returns an error message when `recorded` names a workspace package (modulo case and
/// `-`/`_`) and `caller` names a different workspace package (a sibling) in
/// `workspace_members`.
///
/// Returns `None` when `recorded` is not a workspace package (such as a `crate` override),
/// when `caller` matches `recorded`, or when `caller` is a library target name that does
/// not name a sibling package.
pub(crate) fn sibling_mismatch_error(
    recorded: &str,
    caller: &CrateName,
    workspace_members: &[String],
) -> Option<String> {
    let recorded_parsed: CrateName = recorded.parse().ok()?;
    if recorded_parsed.same_package(caller) {
        return None;
    }
    let find_member = |target: &CrateName| {
        workspace_members.iter().find(|m| {
            m.parse::<CrateName>()
                .is_ok_and(|parsed| parsed.same_package(target))
        })
    };
    let recorded_pkg = find_member(&recorded_parsed)?;
    let sibling = find_member(caller)?;
    let label = if caller.as_str() == sibling {
        format!("`{caller}`")
    } else {
        format!("`{caller}` (package `{sibling}`)")
    };
    Some(format!(
        "cached source holds package `{recorded_pkg}`, not workspace member {label}; \
         cache the workspace root or `{sibling}` directly to read it"
    ))
}

fn write_meta(
    cache: &DocsCache,
    slot: &CacheSlot,
    meta: &CrateMetadata,
) -> Result<(), SourceLoadError> {
    let bytes = serde_json::to_vec_pretty(meta)?;
    write_atomic(&cache.slot_dir(slot).join("source.json"), &bytes)?;
    Ok(())
}

/// Resolves an already-cached `Git` or `Path` source to its [`CacheSlot`],
/// optional workspace member name, and recorded [`CrateVersion`].
///
/// # Errors
///
/// Returns [`SourceLoadError::Invalid`] if the source is not cached or cannot be matched.
pub(crate) fn resolve_cached_source(
    cache: &DocsCache,
    source: &Source,
    crate_name: &CrateName,
    member: Option<&str>,
    variant: Option<&str>,
) -> Result<(CacheSlot, Option<String>, CrateVersion), SourceLoadError> {
    let slot = match source {
        Source::Path { path, name: _ } => {
            let canon = fs::canonicalize(path).map_err(io_err(path))?;
            let slot = CacheSlot::path(&canonical_dir(&canon));
            if !cache.slot_dir(&slot).is_dir() {
                return Err(SourceLoadError::Invalid(format!(
                    "path source `{}` is not cached; call `cache_crate` first",
                    path.display()
                )));
            }
            slot
        }
        Source::Git {
            url,
            reference,
            name: _,
        } => {
            let url_hash = short_sha256_hex(url.as_str().as_bytes(), 16);
            let git_dir = cache.root().join("git").join(&url_hash);
            let refs_index =
                read_json::<GitRefsIndex>(&git_dir.join("refs.json")).unwrap_or_default();
            let mut candidates: Vec<(String, Option<CrateMetadata>, Option<SystemTime>)> =
                fs::read_dir(&git_dir)
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .filter(|e| e.file_type().ok().is_some_and(|ft| ft.is_dir()))
                    .filter_map(|e| {
                        let commit = e.file_name().into_string().ok()?;
                        let meta_path = e.path().join("source.json");
                        let mtime = fs::metadata(&meta_path)
                            .ok()
                            .and_then(|m| m.modified().ok());
                        let meta = read_json::<CrateMetadata>(&meta_path);
                        Some((commit, meta, mtime))
                    })
                    .collect();
            candidates.sort_by(|a, b| a.0.cmp(&b.0));
            let has_commit = |commit: &str| candidates.iter().any(|(c, _, _)| c == commit);
            let label = reference.label();
            let by_label = || {
                refs_index
                    .refs
                    .get(&label)
                    .filter(|e| has_commit(&e.commit))
                    .map(|e| e.commit.clone())
            };
            let newest_matching_meta = |want: &str| {
                candidates
                    .iter()
                    .filter(|(_, m, _)| git_ref_matches(m, want))
                    .max_by_key(|(_, _, mtime)| *mtime)
                    .map(|(c, _, _)| c.clone())
            };
            let picked = match reference {
                GitRef::Rev(r) => pick_git_rev(
                    r,
                    &candidates,
                    by_label().or_else(|| newest_matching_meta(&label)),
                )?,
                GitRef::Branch(_) | GitRef::Tag(_) => {
                    by_label().or_else(|| newest_matching_meta(&label))
                }
                GitRef::Default => by_label()
                    .or_else(|| {
                        refs_index
                            .refs
                            .values()
                            .filter(|e| has_commit(&e.commit))
                            .max_by_key(|e| e.updated_at_nanos)
                            .map(|e| e.commit.clone())
                    })
                    .or_else(|| newest_matching_meta(&label))
                    .or_else(|| (candidates.len() == 1).then(|| candidates[0].0.clone())),
            };
            let Some(commit) = picked else {
                return Err(SourceLoadError::Invalid(format!(
                    "git source `{}` ({label}) is not cached; call `cache_crate` first",
                    url.as_str()
                )));
            };
            CacheSlot::Git { url_hash, commit }
        }
        Source::Registry {
            name: _,
            version: _,
        } => {
            return Err(SourceLoadError::Invalid(
                "registry sources use standard version resolution".into(),
            ));
        }
    };
    let slot_dir = cache.slot_dir(&slot);
    let source_meta = read_json::<CrateMetadata>(&slot_dir.join("source.json"));
    let docs = variant.map_or(CachedDocs::Any, |key| CachedDocs::Variant(key.to_owned()));
    let resolved_member = if let Some(m) = member {
        crate::cache::validate_member_name(m)?;
        if let Some(matched) = find_cached_member(&slot_dir, m, &CachedDocs::Any) {
            Some(matched)
        } else {
            if CachedDocs::Any.is_cached_in(&slot_dir)
                && let Ok(member_crate) = m.parse::<CrateName>()
                && let Some(meta) = source_meta.as_ref()
                && let Some(recorded) = meta.recorded_package_name()
                && let Some(msg) =
                    sibling_mismatch_error(recorded, &member_crate, &meta.workspace_members)
            {
                return Err(SourceLoadError::Invalid(msg));
            }
            return Err(SourceLoadError::Invalid(format!(
                "cached docs not found for member `{m}` in the requested source; call `cache_crate` first"
            )));
        }
    } else if docs.is_cached_in(&slot_dir) {
        None
    } else if let Some(matched) = find_cached_member(&slot_dir, crate_name.as_str(), &docs) {
        Some(matched)
    } else {
        return Err(SourceLoadError::Invalid(format!(
            "cached docs not found for `{crate_name}` in the requested source; call `cache_crate` first"
        )));
    };
    if resolved_member.is_none()
        && let Some(meta) = source_meta.as_ref()
        && let Some(recorded) = meta.recorded_package_name()
        && let Some(msg) = sibling_mismatch_error(recorded, crate_name, &meta.workspace_members)
    {
        return Err(SourceLoadError::Invalid(msg));
    }
    let ver = source_meta
        .and_then(|m| m.version)
        .and_then(|raw| Version::parse(&raw).ok())
        .map_or_else(
            || CrateVersion::new(Version::new(0, 0, 0)),
            CrateVersion::new,
        );
    Ok((slot, resolved_member, ver))
}

/// Looks up a cached workspace member directory under `slot_dir/members/` matching `target`,
/// preferring an exact filename match and falling back to `-`/`_` and ASCII-case equivalence.
fn find_cached_member(slot_dir: &Path, target: &str, docs: &CachedDocs) -> Option<String> {
    let members_dir = slot_dir.join("members");
    let target_parsed = target
        .parse::<CrateName>()
        .ok()
        .filter(|n| n.as_str() == target);
    let mut entries: Vec<String> = fs::read_dir(&members_dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|raw| {
            raw == target
                || target_parsed.as_ref().is_some_and(|tp| {
                    raw.parse::<CrateName>()
                        .ok()
                        .is_some_and(|cand| cand.as_str() == raw && cand.same_package(tp))
                })
        })
        .collect();
    entries.sort_by(|a, b| (a != target).cmp(&(b != target)).then_with(|| a.cmp(b)));
    entries
        .into_iter()
        .find(|name| docs.is_cached_in(&members_dir.join(name)))
}

/// Picks the cached commit slot for a requested Git `rev`.
///
/// A slot name matches exactly. A longer hex rev matches only a slot whose `source.json`
/// records a full commit that starts with it, because slot names keep 12 characters and
/// another commit can share them. Next comes `by_label`, the commit recorded for this rev,
/// then a unique hex prefix of a slot name.
fn pick_git_rev(
    rev: &str,
    candidates: &[(String, Option<CrateMetadata>, Option<SystemTime>)],
    by_label: Option<String>,
) -> Result<Option<String>, SourceLoadError> {
    let is_hex = rev.bytes().all(|b| b.is_ascii_hexdigit());
    let full_commit_matches = |meta: &Option<CrateMetadata>| {
        matches!(
            meta.as_ref().map(|m| &m.origin),
            Some(SourceOrigin::Git {
                url: _,
                reference: _,
                commit: _,
                full_commit: Some(full),
            }) if full.starts_with(rev)
        )
    };
    if let Some((slot, _, _)) = candidates.iter().find(|(slot, meta, _)| {
        slot == rev || (is_hex && rev.len() > slot.len() && full_commit_matches(meta))
    }) {
        return Ok(Some(slot.clone()));
    }
    if by_label.is_some() {
        return Ok(by_label);
    }
    if !is_hex || rev.len() < MIN_REV_PREFIX_LEN {
        return Ok(None);
    }
    let matches: Vec<&str> = candidates
        .iter()
        .map(|(slot, _, _)| slot.as_str())
        .filter(|slot| slot.starts_with(rev))
        .collect();
    match matches.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some((*only).to_owned())),
        many => Err(SourceLoadError::Invalid(format!(
            "ambiguous git rev `{rev}` matches multiple cached commits ({}); pass a longer commit hash",
            many.join(", ")
        ))),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GitRefsIndex {
    refs: BTreeMap<String, GitRefEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GitRefEntry {
    commit: String,
    updated_at_nanos: u128,
}

async fn record_git_ref(
    cache: &DocsCache,
    url_hash: &str,
    ref_label: &str,
    commit: &str,
) -> Result<(), SourceLoadError> {
    let lock_slot = CacheSlot::Git {
        url_hash: url_hash.to_owned(),
        commit: "_refs".to_owned(),
    };
    let _lock = cache.lock_slot(&lock_slot).await?;
    let path = cache.root().join("git").join(url_hash).join("refs.json");
    let mut index = read_json::<GitRefsIndex>(&path).unwrap_or_default();
    let updated_at_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    index.refs.insert(
        ref_label.to_owned(),
        GitRefEntry {
            commit: commit.to_owned(),
            updated_at_nanos,
        },
    );
    write_atomic(&path, &serde_json::to_vec_pretty(&index)?)?;
    Ok(())
}

fn git_ref_matches(meta: &Option<CrateMetadata>, label: &str) -> bool {
    matches!(
        meta.as_ref().map(|m| &m.origin),
        Some(SourceOrigin::Git {
            url: _,
            reference,
            commit: _,
            full_commit: _,
        }) if reference == label
    )
}

fn stored_fingerprint(pre: &SourceFingerprint, post: Option<&SourceFingerprint>) -> String {
    // Absorb a `Cargo.lock` written by cargo during the build only when no other
    // source file changed while rustdoc was running.
    if let Some(post) = post
        && post.without_lock == pre.without_lock
    {
        post.full.clone()
    } else {
        pre.full.clone()
    }
}

fn fingerprint_source_tree(root: &Path) -> Result<Option<SourceFingerprint>, SourceLoadError> {
    fingerprint_source_tree_with_limits(
        root,
        MAX_FINGERPRINT_FILES,
        MAX_FINGERPRINT_FILE_BYTES,
        MAX_FINGERPRINT_TOTAL_BYTES,
    )
}

fn fingerprint_source_tree_with_limits(
    root: &Path,
    max_files: usize,
    max_file_bytes: u64,
    max_total_bytes: u64,
) -> Result<Option<SourceFingerprint>, SourceLoadError> {
    let mut files = Vec::new();
    if !collect_source_files(root, root, max_files, &mut files)? {
        return Ok(None);
    }
    files.sort();
    let mut full_hasher = Sha256::new();
    let mut non_lock_hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total_hashed = 0u64;
    for rel in files {
        // `Cargo.lock` feeds only the full hash, so a lockfile that cargo writes during a build
        // can be told apart from other edits. It never counts toward the total cap, so its
        // size cannot change how the other files hash.
        let is_lock = rel == Path::new("Cargo.lock");
        let mut feed = |bytes: &[u8]| {
            full_hasher.update(bytes);
            if !is_lock {
                non_lock_hasher.update(bytes);
            }
        };
        let full = root.join(&rel);
        let meta = fs::metadata(&full).map_err(io_err(&full))?;
        let len = meta.len();
        feed(rel.as_os_str().as_encoded_bytes());
        feed(&[0]);
        feed(&len.to_le_bytes());
        if len <= max_file_bytes && (is_lock || total_hashed.saturating_add(len) <= max_total_bytes)
        {
            let mut file = File::open(&full)
                .map_err(io_err(&full))?
                .take(max_file_bytes);
            loop {
                let n = file.read(&mut buf).map_err(io_err(&full))?;
                if n == 0 {
                    break;
                }
                feed(&buf[..n]);
                if !is_lock {
                    total_hashed = total_hashed.saturating_add(n as u64);
                }
            }
        } else {
            // File exceeds content-streaming cap: mix in its modification timestamp instead.
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0u128, |d| d.as_nanos());
            feed(b"M");
            feed(&mtime.to_le_bytes());
        }
    }
    Ok(Some(SourceFingerprint {
        full: crate::cache::hex(&full_hasher.finalize()[..16]),
        without_lock: crate::cache::hex(&non_lock_hasher.finalize()[..16]),
    }))
}

/// Collects regular files under `dir`, skipping only the root `target` and `.git` directories.
/// Returns `Ok(false)` if the file count exceeds `max_files`.
fn collect_source_files(
    root: &Path,
    dir: &Path,
    max_files: usize,
    out: &mut Vec<PathBuf>,
) -> Result<bool, SourceLoadError> {
    for entry in fs::read_dir(dir).map_err(io_err(dir))? {
        let entry = entry.map_err(io_err(dir))?;
        let path = entry.path();
        if path == root.join("target") || path == root.join(".git") {
            continue;
        }
        let ft = entry.file_type().map_err(io_err(&path))?;
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if !collect_source_files(root, &path, max_files, out)? {
                return Ok(false);
            }
        } else if ft.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            if out.len() >= max_files {
                return Ok(false);
            }
            out.push(rel.to_path_buf());
        }
    }
    Ok(true)
}

fn canonical_dir(canon: &Path) -> PathBuf {
    if canon.is_file() {
        canon.parent().unwrap_or(canon).to_path_buf()
    } else {
        canon.to_path_buf()
    }
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Copies regular files and directories from `src` into `dst`, skipping symlinks and the
/// top-level entries named in `skip_at_root`.
pub(crate) fn copy_tree(src: &Path, dst: &Path, skip_at_root: &[&str]) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| skip_at_root.contains(&name))
        {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_tree(&path, &target, &[])?;
        } else if ft.is_file() {
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_url_and_ref_validation() {
        assert!(GitUrl::parse("https://github.com/org/repo.git").is_ok());
        assert!(GitUrl::parse("ssh://git@github.com/org/repo.git").is_ok());
        assert!(GitUrl::parse("git@github.com:org/repo.git").is_ok());
        for bad in [
            "",
            "   ",
            "-u=evil",
            "https://example.com/a b",
            "not-a-url",
            "http://github.com/org/repo.git",
            "git://github.com/org/repo.git",
            "file:///tmp/repo",
            "ext::sh -c id",
            "ext::sh",
            "foo::bar",
            "ssh://-oProxyCommand=evil/repo",
            "ssh://user@-oProxyCommand=evil/repo",
            "-oProxyCommand=x:r",
            "user@-oProxyCommand=x:r",
            "https://-evil/org/repo",
            "https://user:secret@github.com/org/repo",
            "ssh://user:secret@github.com/org/repo",
        ] {
            assert!(
                GitUrl::parse(bad).is_err(),
                "expected rejection for `{bad}`"
            );
        }

        assert_eq!(
            GitRef::from_parts(None, None, None).unwrap(),
            GitRef::Default
        );
        assert_eq!(
            GitRef::from_parts(Some("main".into()), None, None).unwrap(),
            GitRef::Branch("main".into())
        );
        assert_eq!(
            GitRef::from_parts(None, Some("v1.0.0".into()), None).unwrap(),
            GitRef::Tag("v1.0.0".into())
        );
        assert!(GitRef::from_parts(Some("main".into()), Some("v1".into()), None).is_err());
        assert!(GitRef::from_parts(Some("--upload-pack=x".into()), None, None).is_err());
        assert!(GitRef::from_parts(Some("a..b".into()), None, None).is_err());
    }

    #[test]
    fn feature_options_normalization_and_keys() {
        let auto = FeatureOptions::new(None, None, None).unwrap();
        assert_eq!(auto, FeatureOptions::Auto);
        assert_eq!(auto.variant_key().unwrap(), None);
        assert_eq!(auto.strategies().len(), 3);
        assert_eq!(
            FeatureOptions::All.variant_key().unwrap().as_deref(),
            Some("v1-2885692ece9ea50d")
        );

        let explicit =
            FeatureOptions::new(Some(vec!["b, a".into(), "a".into()]), None, None).unwrap();
        assert_eq!(
            explicit,
            FeatureOptions::Selected {
                features: vec!["a".into(), "b".into()],
                no_default_features: true,
            }
        );
        let key_a = explicit.variant_key().unwrap().unwrap();
        assert_eq!(key_a, "v1-e7169d98137e639f");

        let with_defaults =
            FeatureOptions::new(Some(vec!["a".into(), "b".into()]), Some(false), None).unwrap();
        assert_eq!(
            with_defaults.variant_key().unwrap().as_deref(),
            Some("v1-3f22cfa09edabcdc")
        );

        assert!(FeatureOptions::new(Some(vec!["a".into()]), None, Some(true)).is_err());
        assert!(FeatureOptions::new(None, Some(true), Some(true)).is_err());
        assert!(FeatureOptions::new(Some(vec!["--evil".into()]), None, None).is_err());
    }

    #[test]
    fn rank_nightly_toolchains_prefers_unpinned_then_newest_dated() {
        let sample = "\
stable-aarch64-apple-darwin (default)
nightly-2026-01-01-aarch64-apple-darwin
nightly-2026-11-25-aarch64-apple-darwin
nightly-aarch64-apple-darwin
beta-aarch64-apple-darwin
";
        assert_eq!(
            rank_nightly_toolchains(sample),
            vec![
                "nightly-aarch64-apple-darwin",
                "nightly-2026-11-25-aarch64-apple-darwin",
                "nightly-2026-01-01-aarch64-apple-darwin",
            ]
        );
    }

    #[test]
    fn git_token_is_scoped_to_github_https_only_and_env_is_hardened() {
        let gh = GitUrl::parse("https://github.com/org/repo.git").unwrap();
        assert!(gh.is_github_https());
        for other in [
            "https://gitlab.com/org/repo.git",
            "https://github.com.evil.com/org/repo.git",
            "ssh://git@github.com/org/repo.git",
            "git@github.com:org/repo.git",
        ] {
            assert!(
                !GitUrl::parse(other).unwrap().is_github_https(),
                "must not attach GitHub token for `{other}`"
            );
        }

        let secret = "ghp_super_secret_token_12345";
        let env_map = |cmd: &Command| -> std::collections::HashMap<String, Option<String>> {
            cmd.as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|val| val.to_string_lossy().into_owned()),
                    )
                })
                .collect()
        };

        let gh_envs = env_map(&build_git_command(
            &["clone", "--", gh.as_str()],
            None,
            Some(secret),
        ));
        assert_eq!(
            gh_envs.get("GIT_ALLOW_PROTOCOL").and_then(|v| v.as_deref()),
            Some("https:ssh")
        );
        assert_eq!(
            gh_envs
                .get("GIT_PROTOCOL_FROM_USER")
                .and_then(|v| v.as_deref()),
            Some("0")
        );
        assert_eq!(
            gh_envs
                .get("GIT_LFS_SKIP_SMUDGE")
                .and_then(|v| v.as_deref()),
            Some("1")
        );
        assert_eq!(
            gh_envs.get("GIT_CONFIG_KEY_1").and_then(|v| v.as_deref()),
            Some("credential.https://github.com.helper")
        );
        assert_eq!(
            gh_envs
                .get("RUST_DOCS_MCP_GIT_TOKEN")
                .and_then(|v| v.as_deref()),
            Some(secret)
        );
        assert_eq!(gh_envs.get("GIT_DIR"), Some(&None));
        assert_eq!(gh_envs.get("GIT_WORK_TREE"), Some(&None));
        assert_eq!(gh_envs.get("GIT_INDEX_FILE"), Some(&None));
        assert!(!gh_envs.contains_key("GIT_ASKPASS"));

        let no_tok_envs = env_map(&build_git_command(
            &["clone", "--", "https://gitlab.com/org/repo.git"],
            None,
            None,
        ));
        assert!(!no_tok_envs.contains_key("GIT_CONFIG_COUNT"));
        assert!(!no_tok_envs.contains_key("RUST_DOCS_MCP_GIT_TOKEN"));

        let cargo_envs = env_map(&build_rustdoc_command(
            &Toolchain::Rustup("nightly".into()),
            &["rustdoc".into()],
            Path::new("."),
            Path::new("."),
        ));
        assert_eq!(cargo_envs.get("GITHUB_TOKEN"), Some(&None));
        assert_eq!(cargo_envs.get("GIT_TOKEN"), Some(&None));
        assert_eq!(cargo_envs.get("CARGO_BUILD_TARGET"), Some(&None));
        assert_eq!(cargo_envs.get("RUSTFLAGS"), Some(&None));
    }

    #[cfg(unix)]
    #[test]
    fn github_credential_helper_only_answers_for_github_com() {
        use std::io::Write as _;
        use std::process::Stdio;

        let secret = "ghp_super_secret_token_12345";
        let run_fill = |host: &str| {
            let mut child = std::process::Command::new("git")
                .args(["credential", "fill"])
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_CONFIG_COUNT", "2")
                .env("GIT_CONFIG_KEY_0", "credential.https://github.com.helper")
                .env("GIT_CONFIG_VALUE_0", "")
                .env("GIT_CONFIG_KEY_1", "credential.https://github.com.helper")
                .env("GIT_CONFIG_VALUE_1", GITHUB_CRED_HELPER)
                .env("RUST_DOCS_MCP_GIT_TOKEN", secret)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            writeln!(
                child.stdin.as_mut().unwrap(),
                "protocol=https\nhost={host}\n"
            )
            .unwrap();
            child.wait_with_output().unwrap()
        };

        let gh_out = run_fill("github.com");
        assert!(gh_out.status.success());
        let stdout = String::from_utf8_lossy(&gh_out.stdout);
        assert!(stdout.contains("username=x-access-token"));
        assert!(stdout.contains(&format!("password={secret}")));

        let other_out = run_fill("example.com");
        assert!(!other_out.status.success());
        assert!(!String::from_utf8_lossy(&other_out.stdout).contains(secret));
    }

    #[test]
    fn tar_extraction_enforces_entry_count_and_gzip_stream_caps() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use tar::{Builder, Header};

        let make_tar_gz = |count: usize| {
            let enc = GzEncoder::new(Vec::new(), Compression::fast());
            let mut builder = Builder::new(enc);
            for i in 0..count {
                let mut h = Header::new_gnu();
                h.set_entry_type(EntryType::Regular);
                h.set_size(0);
                h.set_mode(0o644);
                h.set_cksum();
                builder
                    .append_data(&mut h, format!("demo-0.1.0/f{i}.txt"), &[][..])
                    .unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap()
        };

        let dir = tempfile::TempDir::new().unwrap();
        let dest = dir.path().join("out");
        let archive = make_tar_gz(6);
        let err = extract_crate_tar_gz_with_limits(&archive, &dest, 1024 * 1024, 5).unwrap_err();
        assert!(matches!(err, SourceLoadError::TooManyArchiveEntries(5)));
        assert!(!dest.exists());

        // Oversized PAX header bomb exceeding the decompressed GzDecoder `.take(stream_cap)` limit.
        let enc = GzEncoder::new(Vec::new(), Compression::fast());
        let mut builder = Builder::new(enc);
        let mut pax_hdr = Header::new_ustar();
        pax_hdr.set_entry_type(EntryType::XHeader);
        pax_hdr.set_size(64 * 1024);
        pax_hdr.set_cksum();
        builder
            .append_data(&mut pax_hdr, "PaxHeaders/bomb", &vec![b'0'; 64 * 1024][..])
            .unwrap();
        let bomb = builder.into_inner().unwrap().finish().unwrap();
        let err = extract_crate_tar_gz_with_limits(&bomb, &dest, 1024, 4).unwrap_err();
        assert!(
            matches!(err, SourceLoadError::ArchiveTooLarge(1024)),
            "got: {err:?}"
        );
        assert!(!dest.exists());
    }

    #[test]
    fn stderr_tail_checksum_and_command_error_source_chain() {
        use std::error::Error as _;

        let long = format!("{}FINAL_ERROR_MARKER", "x".repeat(3000));
        let tail = stderr_tail(&long, 2000);
        assert!(tail.len() <= 2000);
        assert!(tail.ends_with("FINAL_ERROR_MARKER"));

        let data = b"hello crate";
        let good = short_sha256_hex(data, 32);
        assert!(verify_sha256_hex(data, &good).is_ok());
        assert!(verify_sha256_hex(data, &"0".repeat(64)).is_err());

        let err = SourceLoadError::CommandIo {
            program: "git",
            source: io::Error::new(io::ErrorKind::NotFound, "missing binary"),
        };
        assert!(err.source().is_some());
    }

    #[test]
    fn path_fingerprint_streams_enforces_caps_and_only_skips_root_target() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/target")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub mod target;\n").unwrap();
        fs::write(root.join("src/target/mod.rs"), "pub fn v1() {}\n").unwrap();
        fs::write(root.join("target/artifact.o"), "build-output-1").unwrap();

        let fp1 = fingerprint_source_tree(root).unwrap().unwrap();

        // Editing root `target/` must NOT change the fingerprint.
        fs::write(root.join("target/artifact.o"), "build-output-2").unwrap();
        assert_eq!(fingerprint_source_tree(root).unwrap().unwrap(), fp1);

        // Editing nested `src/target/mod.rs` MUST change the fingerprint.
        fs::write(root.join("src/target/mod.rs"), "pub fn v2() {}\n").unwrap();
        let fp2 = fingerprint_source_tree(root).unwrap().unwrap();
        assert_ne!(fp1, fp2);

        // File count cap returns `Ok(None)` cleanly.
        assert_eq!(
            fingerprint_source_tree_with_limits(root, 1, 1024, 4096).unwrap(),
            None
        );

        // File size cap avoids loading oversized file bodies while still producing a fingerprint.
        fs::write(root.join("src/big.bin"), vec![b'z'; 2048]).unwrap();
        assert!(
            fingerprint_source_tree_with_limits(root, 100, 1024, 4096)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn git_rev_matches_exact_unique_prefix_or_recorded_full_commit_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let cache = DocsCache::new(dir.path().to_path_buf(), crate::cache::DEFAULT_LRU_CAPACITY);
        let url = GitUrl::parse("https://github.com/example/demo.git").unwrap();
        let crate_name: CrateName = "demo".parse().unwrap();
        let full = "deadbeef00020123456789abcdef0123456789ab";

        // Only `deadbeef0002` records its full commit, as `cache_crate` now writes it.
        for (commit, full_commit) in [
            ("deadbeef0001", None),
            ("deadbeef0002", Some(full)),
            ("cafebabe0001", None),
        ] {
            let slot = CacheSlot::git(url.as_str(), commit.to_owned());
            let slot_dir = cache.slot_dir(&slot);
            fs::create_dir_all(&slot_dir).unwrap();
            fs::write(slot_dir.join("docs.json"), b"{}").unwrap();
            let origin = SourceOrigin::Git {
                url: url.as_str().to_owned(),
                reference: "branch:main".to_owned(),
                commit: commit.to_owned(),
                full_commit: full_commit.map(str::to_owned),
            };
            let meta = CrateMetadata {
                crate_name: Some("demo".to_owned()),
                package_name: None,
                version: Some("0.1.0".to_owned()),
                origin,
                source_path: None,
                workspace_members: Vec::new(),
            };
            fs::write(
                slot_dir.join("source.json"),
                serde_json::to_vec(&meta).unwrap(),
            )
            .unwrap();
        }

        let resolve = |rev: &str| {
            let src = Source::Git {
                url: url.clone(),
                reference: GitRef::Rev(rev.to_owned()),
                name: None,
            };
            resolve_cached_source(&cache, &src, &crate_name, None, None).map(|(slot, _, _)| slot)
        };
        let slot = |commit: &str| CacheSlot::git(url.as_str(), commit.to_owned());

        assert_eq!(resolve("deadbeef0002").unwrap(), slot("deadbeef0002"));
        assert_eq!(resolve("cafebabe").unwrap(), slot("cafebabe0001"));
        assert_eq!(resolve(full).unwrap(), slot("deadbeef0002"));

        let Err(SourceLoadError::Invalid(ambiguous)) = resolve("deadbeef") else {
            panic!("an ambiguous prefix must not pick a commit");
        };
        assert!(
            ambiguous.contains("deadbeef0001") && ambiguous.contains("deadbeef0002"),
            "got: {ambiguous}"
        );
        for rev in [
            // Shorter than the minimum prefix.
            "caf",
            // Not hex, although it starts with a cached commit.
            "deadbeef0002zz",
            // Shares the 12-character slot name but not the recorded full commit.
            "deadbeef0002ffffffffffffffffffffffffffff",
            // Its slot records no full commit to compare with.
            "deadbeef00010123456789abcdef0123456789ab",
        ] {
            assert!(
                matches!(resolve(rev), Err(SourceLoadError::Invalid(_))),
                "`{rev}` must not resolve"
            );
        }
    }

    #[test]
    fn sibling_mismatch_rejects_siblings_and_allows_self_lib_and_override() {
        let members = vec!["ws-x".to_owned(), "ws-y".to_owned()];
        let check = |rec: &str, caller: &str| {
            sibling_mismatch_error(rec, &caller.parse().unwrap(), &members)
        };
        assert!(check("ws-x", "ws-x").is_none());
        assert!(check("ws-x", "ws_x").is_none());
        assert!(check("ws-x", "custom_lib").is_none());
        assert!(check("custom-alias", "ws-y").is_none());
        let err = check("ws-x", "ws-y").expect("sibling must error");
        assert!(err.contains("ws-x") && err.contains("ws-y"), "got: {err}");
        let err_under = check("ws-x", "ws_y").expect("underscore sibling must error");
        assert!(
            err_under.contains("ws-x") && err_under.contains("ws_y") && err_under.contains("ws-y"),
            "got: {err_under}"
        );
        // Underscore spelling recorded in legacy source.json still catches sibling reads.
        let err_legacy_rec = check("ws_x", "ws-y").expect("legacy underscore recorded must error");
        assert!(
            err_legacy_rec.contains("ws-x") && err_legacy_rec.contains("ws-y"),
            "got: {err_legacy_rec}"
        );
    }
}
