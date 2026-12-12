//! MCP cache tools: `cache_crate`, `remove_crate`, and `cache_status`.

use crate::cache::{CacheError, CacheSlot, DocsCache, io_err, matching_package_cache_dirs};
use crate::docs_rs::DocsRsClient;
use crate::domain::{CrateName, CrateVersion, DomainError, VersionSpec};
use crate::sources::{
    self, CrateMetadata, FeatureOptions, GitRef, GitUrl, LoadOptions, LoadedCrate, Source,
    SourceLoadError, read_json,
};
use crate::surface::{self, CacheStatus};
use rmcp::model::{
    CallToolResponse, CallToolResult, ContentBlock, CreateTaskResult, ProgressNotificationParam,
};
use rmcp::schemars;
use rmcp::service::{RequestContext, RoleServer};
use rmcp::task_manager::{TaskContext, TaskExit, TaskManager, TaskOptions};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Tagged source selector for `cache_crate`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SourceParam {
    /// Crates.io crate (docs.rs JSON first, local nightly fallback).
    Registry {
        /// Crate name on crates.io.
        #[serde(rename = "crate")]
        crate_name: String,
        /// Exact semver, semver requirement, or `"latest"` (default: `"latest"`). A cached version that matches `"latest"` or a requirement is kept unless `force` is true.
        version: Option<String>,
    },
    /// Git repository cloned shallowly via `git --depth 1`.
    Git {
        /// Repository URL (`https://`, `ssh://`, or `user@host:path`).
        url: String,
        /// Branch name (mutually exclusive with `tag` and `rev`).
        branch: Option<String>,
        /// Tag name (mutually exclusive with `branch` and `rev`).
        tag: Option<String>,
        /// Commit hash or ref (mutually exclusive with `branch` and `tag`).
        rev: Option<String>,
        /// Optional crate name override.
        #[serde(rename = "crate")]
        crate_name: Option<String>,
    },
    /// Local crate or workspace on disk.
    Path {
        /// Path to the crate/workspace directory or its `Cargo.toml`.
        path: String,
        /// Optional crate name override.
        #[serde(rename = "crate")]
        crate_name: Option<String>,
    },
}

/// Wire parameters for `cache_crate`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CacheCrateParams {
    /// Source to load from (`registry`, `git`, or `path`).
    pub source: SourceParam,
    /// Workspace members to cache (package names or relative paths; omit for all library members).
    pub members: Option<Vec<String>>,
    /// Explicit Cargo features to enable (disables default features unless `no_default_features: false`).
    pub features: Option<Vec<String>>,
    /// Disable default features (`--no-default-features`).
    pub no_default_features: Option<bool>,
    /// Enable all features (`--all-features`).
    pub all_features: Option<bool>,
    /// Re-fetch and rebuild even when already cached.
    #[serde(default)]
    pub force: bool,
}

/// Wire parameters for `remove_crate`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct RemoveCrateParams {
    /// Crate name to remove from the cache.
    #[serde(rename = "crate")]
    pub crate_name: String,
    /// Specific version to remove; omit to remove all cached versions.
    pub version: Option<String>,
}

/// Wire parameters for `cache_status`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CacheStatusParams {
    /// Optional crate name filter.
    pub crates: Option<Vec<String>>,
}

/// Validates and parses a wire [`SourceParam`] into a domain [`Source`].
///
/// # Errors
///
/// Returns [`SourceLoadError`] if any crate name, version, URL, ref, or path is invalid.
pub(crate) fn parse_source_param(source: SourceParam) -> Result<Source, SourceLoadError> {
    match source {
        SourceParam::Registry {
            crate_name,
            version,
        } => Ok(Source::Registry {
            name: crate_name.parse()?,
            version: version
                .as_deref()
                .map_or(Ok(VersionSpec::Latest), str::parse)?,
        }),
        SourceParam::Git {
            url,
            branch,
            tag,
            rev,
            crate_name,
        } => Ok(Source::Git {
            url: GitUrl::parse(&url)?,
            reference: GitRef::from_parts(branch, tag, rev)?,
            name: crate_name.map(|s| s.parse()).transpose()?,
        }),
        SourceParam::Path { path, crate_name } => {
            if path.trim().is_empty() {
                return Err(SourceLoadError::Invalid("path must not be empty".into()));
            }
            Ok(Source::Path {
                path: PathBuf::from(path.trim()),
                name: crate_name.map(|s| s.parse()).transpose()?,
            })
        }
    }
}

/// Validates and parses [`CacheCrateParams`] into domain [`Source`] and [`LoadOptions`].
///
/// # Errors
///
/// Returns [`SourceLoadError`] if any name, version, URL, ref, or feature flag is invalid.
pub fn parse_cache_request(
    params: CacheCrateParams,
) -> Result<(Source, LoadOptions), SourceLoadError> {
    let source = parse_source_param(params.source)?;
    if params.members.as_ref().is_some_and(Vec::is_empty) {
        return Err(SourceLoadError::Invalid(
            "`members` must not be empty; omit it to build all library members".into(),
        ));
    }
    let features = FeatureOptions::new(
        params.features,
        params.no_default_features,
        params.all_features,
    )?;
    Ok((
        source,
        LoadOptions {
            features,
            members: params.members,
            force: params.force,
            deadline: None,
        },
    ))
}

/// Builds [`TaskOptions`] whose TTL covers at least `deadline` plus a retention buffer.
pub fn cache_task_options(deadline: Duration) -> TaskOptions {
    let ttl_ms = u64::try_from(deadline.as_millis())
        .unwrap_or(u64::MAX)
        .saturating_add(60_000);
    TaskOptions::new()
        .with_ttl_ms(ttl_ms)
        .with_status_message("Starting crate cache")
}

/// Executes `cache_crate`: validates upfront, spawns an MCP task only when the client
/// supports tasks, and otherwise blocks with `notifications/progress` and cancellation.
pub async fn handle_cache_crate(
    cache: Arc<DocsCache>,
    docs_rs: DocsRsClient,
    tasks: &TaskManager,
    params: CacheCrateParams,
    context: RequestContext<RoleServer>,
) -> CallToolResponse {
    let (source, options) = match parse_cache_request(params) {
        Ok(parsed) => parsed,
        Err(err) => return CallToolResponse::Complete(text_result(true, format_error_chain(&err))),
    };
    if context
        .client_capabilities()
        .is_some_and(|c| c.supports_tasks())
    {
        let task = tasks.spawn(
            cache_task_options(options.effective_deadline()),
            move |task_ctx| {
                Box::pin(async move {
                    let cancel_ctx = task_ctx.clone();
                    run_with_progress(
                        &cache,
                        &docs_rs,
                        &source,
                        &options,
                        &context,
                        Some(task_ctx),
                        cancel_ctx.cancelled(),
                    )
                    .await
                    .map(load_outcome_result)
                    .ok_or(TaskExit::Cancelled)
                })
            },
        );
        return CallToolResponse::Task(CreateTaskResult::new(task));
    }
    let result = run_with_progress(
        &cache,
        &docs_rs,
        &source,
        &options,
        &context,
        None,
        context.ct.cancelled(),
    )
    .await
    .map_or_else(
        || text_result(true, "cache_crate cancelled"),
        load_outcome_result,
    );
    CallToolResponse::Complete(result)
}

fn load_outcome_result(outcome: Result<LoadedCrate, SourceLoadError>) -> CallToolResult {
    match outcome {
        Ok(loaded) => text_result(false, format_loaded(&loaded)),
        Err(err) => text_result(true, format_error_chain(&err)),
    }
}

async fn run_with_progress<C: Future<Output = ()>>(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    source: &Source,
    options: &LoadOptions,
    context: &RequestContext<RoleServer>,
    task_ctx: Option<TaskContext>,
    cancelled: C,
) -> Option<Result<LoadedCrate, SourceLoadError>> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (peer, token) = (context.peer.clone(), context.meta.get_progress_token());
    let forwarder = tokio::spawn(async move {
        let mut step = 0u64;
        while let Some(msg) = rx.recv().await {
            step += 1;
            if let Some(ctx) = &task_ctx {
                ctx.set_status_message(msg.clone());
            }
            if let Some(tok) = &token {
                let p = ProgressNotificationParam::new(tok.clone(), step as f64).with_message(msg);
                let _ = peer.notify_progress(p).await;
            }
        }
    });
    let outcome = tokio::select! {
        biased;
        () = cancelled => None,
        res = sources::load(cache, docs_rs, source, options, Some(&tx)) => Some(res),
    };
    drop(tx);
    let _ = forwarder.await;
    outcome
}

/// Removes one version or all versions of a cached crate from disk and memory.
///
/// # Errors
///
/// Returns [`SourceLoadError`] if the crate name or version is invalid, or on I/O failure.
pub async fn remove_crate(
    cache: &DocsCache,
    params: RemoveCrateParams,
) -> Result<String, SourceLoadError> {
    let name: CrateName = params.crate_name.parse()?;
    let version = params
        .version
        .as_deref()
        .map(|raw| {
            Version::parse(raw.trim())
                .map(CrateVersion::new)
                .map_err(|source| DomainError::InvalidVersionSpec {
                    input: raw.to_owned(),
                    source,
                })
        })
        .transpose()?;
    let root = cache.root().to_path_buf();

    // Discover matching slots, then lock each slot with the same single-flight lock used by builds.
    let (slots_to_remove, symlink_roots, dir_roots) = {
        let (root_c, name_c, ver_c) = (root.clone(), name.clone(), version.clone());
        tokio::task::spawn_blocking(move || {
            let mut slots = Vec::new();
            let mut symlink_roots = Vec::new();
            let mut dir_roots = Vec::new();
            // Discover entries solely from `fs::read_dir` so case-insensitive filesystems
            // visit each physical entry once under its real on-disk name and slot lock.
            for reg_name in matching_package_cache_dirs(&root_c, &name_c) {
                let crate_root = root_c.join("crates").join(reg_name.as_str());
                let symlink_root =
                    fs::symlink_metadata(&crate_root).is_ok_and(|m| m.file_type().is_symlink());
                if symlink_root {
                    symlink_roots.push(crate_root);
                    continue;
                }
                dir_roots.push(crate_root.clone());
                if let Some(ver) = &ver_c {
                    let target = crate_root.join(ver.to_string());
                    if fs::symlink_metadata(&target).is_ok() {
                        slots.push((CacheSlot::registry(reg_name.clone(), ver.clone()), target));
                    }
                } else if let Ok(rd) = fs::read_dir(&crate_root) {
                    for e in rd.flatten() {
                        if let Ok(raw) = e.file_name().into_string()
                            && let Ok(v) = Version::parse(&raw)
                        {
                            slots.push((
                                CacheSlot::registry(reg_name.clone(), CrateVersion::new(v)),
                                e.path(),
                            ));
                        }
                    }
                }
            }
            let ver_filter = ver_c.as_ref().map(ToString::to_string);
            for (url_hash, url_dir) in surface::sorted_subdirs(&root_c.join("git")) {
                for (commit, slot_dir) in surface::sorted_subdirs(&url_dir) {
                    if slot_matches(&slot_dir, &name_c, ver_filter.as_deref()) {
                        slots.push((
                            CacheSlot::Git {
                                url_hash: url_hash.clone(),
                                commit,
                            },
                            slot_dir,
                        ));
                    }
                }
            }
            for (path_hash, slot_dir) in surface::sorted_subdirs(&root_c.join("path")) {
                if slot_matches(&slot_dir, &name_c, ver_filter.as_deref()) {
                    slots.push((CacheSlot::Path { path_hash }, slot_dir));
                }
            }
            (slots, symlink_roots, dir_roots)
        })
        .await
        .map_err(CacheError::from)?
    };

    let mut freed_total = 0u64;
    let mut removed_any = false;

    if version.is_none() {
        for link_path in symlink_roots {
            tokio::task::spawn_blocking(move || {
                fs::remove_file(&link_path).map_err(io_err(&link_path))
            })
            .await
            .map_err(CacheError::from)??;
            removed_any = true;
        }
    }

    for (slot, target) in &slots_to_remove {
        let _lock = cache.lock_slot(slot).await?;
        let target_c = target.clone();
        let removed_bytes =
            tokio::task::spawn_blocking(move || -> Result<Option<u64>, SourceLoadError> {
                let Ok(meta) = fs::symlink_metadata(&target_c) else {
                    return Ok(None);
                };
                if meta.file_type().is_symlink() {
                    fs::remove_file(&target_c).map_err(io_err(&target_c))?;
                    return Ok(Some(0));
                }
                let freed = surface::dir_size(&target_c);
                fs::remove_dir_all(&target_c).map_err(io_err(&target_c))?;
                if let Some(parent) = target_c.parent()
                    && fs::read_dir(parent).is_ok_and(|mut it| it.next().is_none())
                {
                    let _ = fs::remove_dir(parent);
                }
                Ok(Some(freed))
            })
            .await
            .map_err(CacheError::from)??;
        if let Some(b) = removed_bytes {
            removed_any = true;
            freed_total = freed_total.saturating_add(b);
            cache.evict_slot(slot).await;
        }
    }

    // Remove empty crate directories if all versions were removed.
    if version.is_none() {
        let _ = tokio::task::spawn_blocking(move || {
            for crate_root in dir_roots {
                if fs::symlink_metadata(&crate_root).is_ok_and(|m| m.is_dir())
                    && fs::read_dir(&crate_root).is_ok_and(|mut it| it.next().is_none())
                {
                    let _ = fs::remove_dir(&crate_root);
                }
            }
        })
        .await;
    }

    let removed = removed_any.then_some(freed_total);
    cache.evict(&name, version.as_ref()).await;
    let label = version.as_ref().map_or_else(
        || format!("{name} (all versions)"),
        |v| format!("{name} {v}"),
    );
    Ok(match removed {
        Some(b) => format!("Removed {label} (freed {}).", surface::human_bytes(b)),
        None => format!("Not cached: {label} (nothing removed)."),
    })
}

/// Inspects cached crates, versions, feature variants, members, and disk sizes.
///
/// # Errors
///
/// Returns [`SourceLoadError`] if any filter name is invalid or scanning fails.
pub async fn cache_status(
    cache: &DocsCache,
    params: CacheStatusParams,
) -> Result<CacheStatus, SourceLoadError> {
    let requested: Option<Vec<CrateName>> = params
        .crates
        .map(|list| list.into_iter().map(|s| s.parse::<CrateName>()).collect())
        .transpose()?;
    let root = cache.root().to_path_buf();
    Ok(tokio::task::spawn_blocking(move || {
        let allowed = requested.map(|names| expand_allowed_crate_names(&root, &names));
        surface::scan_cache_sync(&root, allowed.as_ref())
    })
    .await
    .map_err(CacheError::from)?)
}

/// Expands requested crate filters in a single pass across registry, Git, and Path slots so
/// `-`/`_` and ASCII-case variants match every cached source kind without modifying `surface.rs`.
fn expand_allowed_crate_names(root: &Path, requested: &[CrateName]) -> HashSet<String> {
    let wanted_keys: HashSet<String> = requested.iter().map(CrateName::normalized_key).collect();
    let mut allowed: HashSet<String> = requested.iter().map(|n| n.as_str().to_owned()).collect();
    let mut record_if_matches = |raw: &str| {
        if let Ok(parsed) = raw.parse::<CrateName>()
            && parsed.as_str() == raw
            && wanted_keys.contains(&parsed.normalized_key())
        {
            allowed.insert(raw.to_owned());
        }
    };
    if let Ok(entries) = fs::read_dir(root.join("crates")) {
        for entry in entries.flatten() {
            if let Ok(raw) = entry.file_name().into_string() {
                record_if_matches(&raw);
            }
        }
    }
    for (_, url_dir) in surface::sorted_subdirs(&root.join("git")) {
        for (_, slot_dir) in surface::sorted_subdirs(&url_dir) {
            if let Some(name) =
                read_json::<CrateMetadata>(&slot_dir.join("source.json")).and_then(|m| m.crate_name)
            {
                record_if_matches(&name);
            }
        }
    }
    for (_, slot_dir) in surface::sorted_subdirs(&root.join("path")) {
        if let Some(name) =
            read_json::<CrateMetadata>(&slot_dir.join("source.json")).and_then(|m| m.crate_name)
        {
            record_if_matches(&name);
        }
    }
    allowed
}

fn slot_matches(slot_dir: &Path, name: &CrateName, version: Option<&str>) -> bool {
    let Some(meta) = read_json::<CrateMetadata>(&slot_dir.join("source.json")) else {
        return false;
    };
    meta.crate_name
        .as_deref()
        .and_then(|raw| raw.parse::<CrateName>().ok())
        .is_some_and(|recorded| recorded.same_package(name))
        && version.is_none_or(|v| meta.version.as_deref() == Some(v))
}

/// Formats a [`LoadedCrate`] outcome as concise Markdown.
pub fn format_loaded(loaded: &LoadedCrate) -> String {
    let status = if loaded.from_cache {
        "Already cached"
    } else {
        "Cached"
    };
    let mut out = format!(
        "{status}: {} {} ({})",
        loaded.crate_name, loaded.version, loaded.origin
    );
    if let Some(src) = &loaded.source_path {
        let _ = write!(out, "\n- source: {}", src.display());
    }
    for e in &loaded.entries {
        let target = e.member.as_deref().unwrap_or("root");
        let tc = e
            .toolchain
            .as_deref()
            .map_or(String::new(), |t| format!(", toolchain: {t}"));
        let _ = write!(
            out,
            "\n- {target}: features={}, format=v{}{tc}",
            e.effective_features, e.format_version
        );
    }
    out
}

pub(crate) fn format_error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut msg = err.to_string();
    let mut cur = err.source();
    while let Some(src) = cur {
        let s = src.to_string();
        if !s.is_empty() && !msg.contains(&s) {
            let _ = write!(msg, "\ncaused by: {s}");
        }
        cur = src.source();
    }
    msg
}

fn text_result(is_error: bool, msg: impl Into<String>) -> CallToolResult {
    let block = vec![ContentBlock::text(msg)];
    if is_error {
        CallToolResult::error(block)
    } else {
        CallToolResult::success(block)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    use std::fmt;

    #[derive(Debug)]
    struct InnerErr;
    impl fmt::Display for InnerErr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("root TLS failure")
        }
    }
    impl Error for InnerErr {}

    #[derive(Debug)]
    struct OuterErr(InnerErr);
    impl fmt::Display for OuterErr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("request failed")
        }
    }
    impl Error for OuterErr {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn format_error_chain_preserves_nested_sources() {
        let msg = format_error_chain(&OuterErr(InnerErr));
        assert!(msg.contains("request failed"), "got: {msg}");
        assert!(msg.contains("caused by: root TLS failure"), "got: {msg}");
    }

    #[tokio::test]
    async fn cache_status_and_remove_crate_handle_git_aliases_mixed_case_and_padded_dirs() {
        use crate::cache::{DEFAULT_LRU_CAPACITY, write_atomic};
        use crate::sources::SourceOrigin;

        const MINIMAL: &[u8] = br#"{"root":0,"format_version":61,"index":{"0":{"id":0,"name":"demo","inner":{"module":{"items":[]}}}},"paths":{}}"#;

        let dir = tempfile::TempDir::new().unwrap();
        let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);

        // 1. Git slot matches alternate `-`/`_` spelling in `cache_status` and `remove_crate`.
        let git_slot = CacheSlot::git("https://example.com/git-demo.git", "deadbeef1234".into());
        let git_dir = cache.slot_dir(&git_slot);
        write_atomic(&git_dir.join("docs.json"), MINIMAL).unwrap();
        let git_meta = CrateMetadata {
            crate_name: Some("git-demo".into()),
            package_name: Some("git-demo".into()),
            version: Some("0.1.0+git.deadbeef1234".into()),
            origin: SourceOrigin::Git {
                url: "https://example.com/git-demo.git".into(),
                reference: "HEAD".into(),
                commit: "deadbeef1234".into(),
                full_commit: None,
            },
            source_path: None,
            workspace_members: Vec::new(),
        };
        write_atomic(
            &git_dir.join("source.json"),
            &serde_json::to_vec(&git_meta).unwrap(),
        )
        .unwrap();
        let st = cache_status(
            &cache,
            CacheStatusParams {
                crates: Some(vec!["git_demo".into()]),
            },
        )
        .await
        .unwrap();
        assert!(
            st.entries.iter().any(|e| e.name == "git-demo"),
            "got: {:?}",
            st.entries
        );
        let removed_git = remove_crate(
            &cache,
            RemoveCrateParams {
                crate_name: "git_demo".into(),
                version: None,
            },
        )
        .await
        .unwrap();
        assert!(removed_git.starts_with("Removed "), "got: {removed_git}");
        assert!(!git_dir.exists());

        // 2. Whitespace-padded registry directory is excluded from filtered `cache_status`.
        write_atomic(
            &dir.path().join("crates/ foo-bar /0.1.0/docs.json"),
            MINIMAL,
        )
        .unwrap();
        let padded = cache_status(
            &cache,
            CacheStatusParams {
                crates: Some(vec!["foo_bar".into()]),
            },
        )
        .await
        .unwrap();
        assert!(padded.crates.is_empty(), "got: {:?}", padded.crates);
        assert!(padded.entries.is_empty(), "got: {:?}", padded.entries);

        // 3. Mixed-case registry directory and symlink root are removed once under their real
        // on-disk names without double-unlink errors on case-insensitive filesystems.
        write_atomic(
            &dir.path().join("crates/Mixed_Case/0.1.0/docs.json"),
            MINIMAL,
        )
        .unwrap();
        let removed_mixed = remove_crate(
            &cache,
            RemoveCrateParams {
                crate_name: "mixed_case".into(),
                version: None,
            },
        )
        .await
        .unwrap();
        assert!(
            removed_mixed.starts_with("Removed "),
            "got: {removed_mixed}"
        );
        assert!(!dir.path().join("crates/Mixed_Case").exists());

        #[cfg(unix)]
        {
            let target = tempfile::TempDir::new().unwrap();
            let marker = target.path().join("keep.txt");
            fs::write(&marker, "untouched").unwrap();
            let link = dir.path().join("crates/Linked_Crate");
            std::os::unix::fs::symlink(target.path(), &link).unwrap();
            let removed_link = remove_crate(
                &cache,
                RemoveCrateParams {
                    crate_name: "linked_crate".into(),
                    version: None,
                },
            )
            .await
            .unwrap();
            assert!(removed_link.starts_with("Removed "), "got: {removed_link}");
            assert!(fs::symlink_metadata(&link).is_err());
            assert!(marker.is_file(), "symlink target must remain intact");
        }
    }
}
