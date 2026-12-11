//! MCP cache tools: `cache_crate`, `remove_crate`, and `cache_status`.

use crate::cache::{CacheError, CacheSlot, DocsCache};
use crate::docs_rs::DocsRsClient;
use crate::domain::{CrateName, CrateVersion, DomainError, VersionSpec};
use crate::sources::{
    self, CrateMetadata, FeatureOptions, GitRef, GitUrl, LoadOptions, LoadPhase, LoadedCrate,
    Source, SourceLoadError, VariantMetadata, read_json,
};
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
        /// Exact semver, semver requirement, or `"latest"` (default: `"latest"`).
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
                    match run_with_progress(
                        &cache,
                        &docs_rs,
                        &source,
                        &options,
                        &context,
                        Some(task_ctx),
                        cancel_ctx.cancelled(),
                    )
                    .await
                    {
                        Some(Ok(loaded)) => Ok(text_result(false, format_loaded(&loaded))),
                        Some(Err(err)) => Ok(text_result(true, format_error_chain(&err))),
                        None => Err(TaskExit::Cancelled),
                    }
                })
            },
        );
        return CallToolResponse::Task(CreateTaskResult::new(task));
    }
    let result = match run_with_progress(
        &cache,
        &docs_rs,
        &source,
        &options,
        &context,
        None,
        context.ct.cancelled(),
    )
    .await
    {
        Some(Ok(loaded)) => text_result(false, format_loaded(&loaded)),
        Some(Err(err)) => text_result(true, format_error_chain(&err)),
        None => text_result(true, "cache_crate cancelled"),
    };
    CallToolResponse::Complete(result)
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
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(LoadPhase, String)>();
    let (peer, token) = (context.peer.clone(), context.meta.get_progress_token());
    let forwarder = tokio::spawn(async move {
        let mut step = 0u64;
        while let Some((_phase, msg)) = rx.recv().await {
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
    let name_str = name.as_str().to_owned();
    let ver_str = version.as_ref().map(ToString::to_string);

    // Discover matching slots, then lock each slot with the same single-flight lock used by builds.
    let (slots_to_remove, crate_root_is_symlink) = {
        let root_c = root.clone();
        let name_c = name.clone();
        let ver_c = version.clone();
        tokio::task::spawn_blocking(move || {
            let mut slots = Vec::new();
            let crate_root = root_c.join("crates").join(name_c.as_str());
            let symlink_root =
                fs::symlink_metadata(&crate_root).is_ok_and(|m| m.file_type().is_symlink());
            if !symlink_root {
                if let Some(ver) = &ver_c {
                    let target = crate_root.join(ver.to_string());
                    if fs::symlink_metadata(&target).is_ok() {
                        slots.push((CacheSlot::registry(name_c.clone(), ver.clone()), target));
                    }
                } else if let Ok(rd) = fs::read_dir(&crate_root) {
                    for e in rd.flatten() {
                        if let Ok(raw) = e.file_name().into_string()
                            && let Ok(v) = Version::parse(&raw)
                        {
                            slots.push((
                                CacheSlot::registry(name_c.clone(), CrateVersion::new(v)),
                                e.path(),
                            ));
                        }
                    }
                }
            }
            let ver_s = ver_c.as_ref().map(ToString::to_string);
            for (url_hash, url_dir) in sorted_subdirs(&root_c.join("git")) {
                for (commit, slot_dir) in sorted_subdirs(&url_dir) {
                    if slot_matches(&slot_dir, name_c.as_str(), ver_s.as_deref()) {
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
            for (path_hash, slot_dir) in sorted_subdirs(&root_c.join("path")) {
                if slot_matches(&slot_dir, name_c.as_str(), ver_s.as_deref()) {
                    slots.push((CacheSlot::Path { path_hash }, slot_dir));
                }
            }
            (slots, symlink_root)
        })
        .await
        .map_err(CacheError::from)?
    };

    let mut freed_total = 0u64;
    let mut removed_any = false;

    if crate_root_is_symlink && ver_str.is_none() {
        let link_path = root.join("crates").join(&name_str);
        tokio::task::spawn_blocking(move || {
            fs::remove_file(&link_path).map_err(SourceLoadError::io(&link_path))
        })
        .await
        .map_err(CacheError::from)??;
        removed_any = true;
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
                    fs::remove_file(&target_c).map_err(SourceLoadError::io(&target_c))?;
                    return Ok(Some(0));
                }
                let freed = dir_size(&target_c);
                fs::remove_dir_all(&target_c).map_err(SourceLoadError::io(&target_c))?;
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

    // Remove empty crate directory if all versions were removed.
    if ver_str.is_none() && !crate_root_is_symlink {
        let crate_root = root.join("crates").join(&name_str);
        let _ = tokio::task::spawn_blocking(move || {
            if fs::symlink_metadata(&crate_root).is_ok_and(|m| m.is_dir())
                && fs::read_dir(&crate_root).is_ok_and(|mut it| it.next().is_none())
            {
                let _ = fs::remove_dir(&crate_root);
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
        Some(b) => format!("Removed {label} (freed {}).", human_bytes(b)),
        None => format!("Not cached: {label} (nothing removed)."),
    })
}

/// Inspects cached crates, versions, feature variants, members, and disk sizes as Markdown.
///
/// # Errors
///
/// Returns [`SourceLoadError`] if any filter name is invalid or scanning fails.
pub async fn cache_status(
    cache: &DocsCache,
    params: CacheStatusParams,
) -> Result<String, SourceLoadError> {
    let allowed: Option<HashSet<String>> = params
        .crates
        .map(|list| {
            list.into_iter()
                .map(|s| s.parse::<CrateName>().map(|n| n.as_str().to_owned()))
                .collect()
        })
        .transpose()?;
    let root = cache.root().to_path_buf();
    Ok(
        tokio::task::spawn_blocking(move || render_status(&root, allowed.as_ref()))
            .await
            .map_err(CacheError::from)?,
    )
}

fn slot_matches(slot_dir: &Path, name: &str, version: Option<&str>) -> bool {
    let Some(meta) = read_json::<CrateMetadata>(&slot_dir.join("source.json")) else {
        return false;
    };
    meta.crate_name.as_deref() == Some(name)
        && version.is_none_or(|v| meta.version.as_deref() == Some(v))
}

fn render_status(cache_root: &Path, allowed: Option<&HashSet<String>>) -> String {
    let mut entries: Vec<(String, String, PathBuf)> = Vec::new();
    for (name, path) in sorted_subdirs(&cache_root.join("crates")) {
        for (ver, ver_dir) in sorted_subdirs(&path) {
            entries.push((name.clone(), ver, ver_dir));
        }
    }
    for (_, url_dir) in sorted_subdirs(&cache_root.join("git")) {
        for (commit, slot_dir) in sorted_subdirs(&url_dir) {
            let meta = read_json::<CrateMetadata>(&slot_dir.join("source.json"));
            let name = meta
                .as_ref()
                .and_then(|m| m.crate_name.clone())
                .unwrap_or_else(|| "git".into());
            let ver = meta
                .as_ref()
                .and_then(|m| m.version.clone())
                .unwrap_or(commit);
            entries.push((name, ver, slot_dir));
        }
    }
    for (hash, slot_dir) in sorted_subdirs(&cache_root.join("path")) {
        let meta = read_json::<CrateMetadata>(&slot_dir.join("source.json"));
        let name = meta
            .as_ref()
            .and_then(|m| m.crate_name.clone())
            .unwrap_or_else(|| "path".into());
        let ver = meta
            .as_ref()
            .and_then(|m| m.version.clone())
            .unwrap_or(hash);
        entries.push((name, ver, slot_dir));
    }
    entries.retain(|(n, _, _)| allowed.is_none_or(|set| set.contains(n)));
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let (mut rows, mut crates_seen, mut n_vers, mut total_bytes) =
        (Vec::new(), HashSet::new(), 0usize, 0u64);
    for (name, ver, ver_dir) in entries {
        let variants = scan_variants(&ver_dir);
        let members: Vec<_> = sorted_subdirs(&ver_dir.join("members"))
            .into_iter()
            .filter_map(|(m, mp)| {
                let v = scan_variants(&mp);
                (!v.is_empty()).then_some((m, v))
            })
            .collect();
        if variants.is_empty() && members.is_empty() {
            continue;
        }
        crates_seen.insert(name.clone());
        let size = dir_size(&ver_dir);
        n_vers += 1;
        total_bytes = total_bytes.saturating_add(size);
        let origin = read_json::<CrateMetadata>(&ver_dir.join("source.json"))
            .map_or_else(|| "cached".into(), |m| m.origin.to_string());
        let mut block = format!("\n\n## {name} {ver} [{origin}] ({})", human_bytes(size));
        for (l, b) in variants {
            let _ = write!(block, "\n- variant `{l}` ({})", human_bytes(b));
        }
        for (m, mv) in members {
            let vs = mv
                .iter()
                .map(|(l, b)| format!("`{l}` ({})", human_bytes(*b)))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(block, "\n- member `{m}`: {vs}");
        }
        rows.push(block);
    }
    if rows.is_empty() {
        return "Cache is empty.".into();
    }
    let mut out = format!(
        "Cache: {} crate(s), {n_vers} version(s), {}",
        crates_seen.len(),
        human_bytes(total_bytes)
    );
    rows.iter().for_each(|b| out.push_str(b));
    out
}

fn sorted_subdirs(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<_> = rd
        .filter_map(Result::ok)
        .filter(|e| e.file_type().ok().is_some_and(|ft| ft.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok().map(|n| (n, e.path())))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn scan_variants(base: &Path) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let check = |json: &Path, fallback: &str| {
        let len = fs::metadata(json).ok().filter(fs::Metadata::is_file)?.len();
        let label = match json
            .parent()
            .and_then(|p| read_json::<VariantMetadata>(&p.join("variant.json")))
        {
            Some(vm) if vm.requested == vm.effective => vm.requested.to_string(),
            Some(vm) => format!("{} (effective: {})", vm.requested, vm.effective),
            None => fallback.to_owned(),
        };
        Some((label, len))
    };
    if let Some(v) = check(&base.join("docs.json"), "auto") {
        out.push(v);
    }
    for (dir_name, dir_path) in sorted_subdirs(&base.join("variants")) {
        if let Some(v) = check(&dir_path.join("docs.json"), &dir_name) {
            out.push(v);
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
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

fn format_error_chain(err: &(dyn std::error::Error + 'static)) -> String {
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

fn dir_size(path: &Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(path) else {
        return 0;
    };
    if m.is_file() {
        return m.len();
    }
    if !m.is_dir() {
        return 0;
    }
    fs::read_dir(path)
        .map(|rd| rd.filter_map(Result::ok).map(|e| dir_size(&e.path())).sum())
        .unwrap_or(0)
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: &[(f64, &str)] = &[
        (1024.0 * 1024.0 * 1024.0, "GiB"),
        (1024.0 * 1024.0, "MiB"),
        (1024.0, "KiB"),
    ];
    let b = bytes as f64;
    for &(scale, unit) in UNITS {
        if b >= scale {
            return format!("{:.1} {unit}", b / scale);
        }
    }
    format!("{bytes} B")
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
}
