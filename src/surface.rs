//! MCP surface metadata, structured output helpers, resources, and completions.

use crate::cache::{CacheSlot, CachedDocs, DocsCache, ReadableDocs};
use crate::docs_rs::SourceError;
use crate::domain::{CrateName, CrateVersion, ItemPath, VersionSpec};
use crate::mcp::{GetItemParams, McpServer, ToolError};
use crate::rustdoc::LOCAL_CRATE_ID;
use crate::source::{self, SourceReadError};
use crate::sources::{CrateMetadata, VariantMetadata, read_json};
use rmcp::handler::server::common::{reject_cursor, schema_for_output};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::model::{
    CacheScope, CallToolResponse, CallToolResult, CompleteRequestParams, CompleteResult,
    CompletionInfo, ContentBlock, JsonObject, ListResourceTemplatesResult, ListResourcesResult,
    PaginatedRequestParams, ProtocolVersion, ReadResourceResult, Reference, Resource,
    ResourceContents, ResourceTemplate, ToolAnnotations,
};
use rmcp::{ErrorData, schemars};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fmt::{Display, Write as _};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

/// Server instructions teaching all six 1.0 tools in three lines.
pub const SERVER_INSTRUCTIONS: &str = "\
Inspect Rust crate docs from docs.rs or local builds: use search_items to find items, get_item for signatures, docs, methods, and source, and crate_overview for module trees, features, and deps.
Read tools auto-cache crates on first use; call cache_crate to pre-warm or refresh a crate, cache_status to inspect cached crates, and remove_crate to delete cached data.
Cached data is also readable as MCP resources under rustdoc://cache, rustdoc://{crate}/{version}/item/{path}, and rustdoc://{crate}/{version}/source/{file}.";
/// Fixed resource URI exposing the current local cache inventory.
pub const CACHE_RESOURCE_URI: &str = "rustdoc://cache";
/// Resource URI template for reading a crate item's Markdown documentation.
pub const ITEM_RESOURCE_TEMPLATE: &str = "rustdoc://{crate}/{version}/item/{path}";
/// Resource URI template for reading a cached crate source file.
pub const SOURCE_RESOURCE_TEMPLATE: &str = "rustdoc://{crate}/{version}/source/{file}";
/// Cache hint TTL for immutable crates.io release artifacts (30 days in ms).
pub const IMMUTABLE_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
/// Cache hint TTL for mutable version selectors (`latest` or ranges, 5 minutes in ms).
pub const MUTABLE_VERSION_TTL_MS: u64 = 5 * 60 * 1_000;

/// Declarative MCP metadata for one tool, shared across all slices (`mcp.md` §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolMeta {
    /// Registered MCP tool name.
    pub name: &'static str,
    /// Human-readable display title.
    pub title: &'static str,
    /// `[read_only, destructive, idempotent, open_world]` annotation hints.
    pub hints: [bool; 4],
    /// Whether the tool emits structured output (`outputSchema` + `structuredContent`).
    pub structured_output: bool,
}

/// Single source of truth for titles, hints (`mcp.md` §4), and structured-output policy.
#[rustfmt::skip]
pub const TOOL_SPECS: &[ToolMeta] = &[
    ToolMeta { name: "cache_crate",    title: "Cache Rust Crate Documentation", hints: [false, false, true, true],  structured_output: false },
    ToolMeta { name: "remove_crate",   title: "Remove Cached Rust Crate",       hints: [false, true,  true, false], structured_output: false },
    ToolMeta { name: "cache_status",   title: "Inspect Documentation Cache",    hints: [true,  false, true, false], structured_output: true },
    ToolMeta { name: "crate_overview", title: "Inspect Crate Overview",         hints: [true,  false, true, true],  structured_output: true },
    ToolMeta { name: "search_items",   title: "Search Crate Items",             hints: [true,  false, true, true],  structured_output: true },
    ToolMeta { name: "get_item",       title: "Get Rust Item Documentation",    hints: [true,  false, true, true],  structured_output: false },
];

/// Applies canonical titles, annotations, and output-schema policy from [`TOOL_SPECS`].
pub fn apply_tool_metadata<S>(router: &mut ToolRouter<S>) {
    for route in router.map.values_mut() {
        if let Some(spec) = TOOL_SPECS
            .iter()
            .find(|s| s.name == route.attr.name.as_ref())
        {
            let [ro, d, id, ow] = spec.hints;
            route.attr.title = Some(spec.title.to_owned());
            route.attr.annotations = Some(
                ToolAnnotations::new()
                    .read_only(ro)
                    .destructive(d)
                    .idempotent(id)
                    .open_world(ow),
            );
            if !spec.structured_output {
                route.attr.output_schema = None;
            } else if route.attr.output_schema.is_none() {
                route.attr.output_schema = match spec.name {
                    "cache_status" => Some(output_schema::<CacheStatus>()),
                    "crate_overview" => {
                        Some(output_schema::<crate::overview::CrateOverviewOutput>())
                    }
                    "search_items" => Some(output_schema::<crate::search::SearchOutput>()),
                    _ => None,
                };
            }
        }
    }
}

/// Generates a JSON Schema 2020-12 output schema for structured tool outputs.
pub fn output_schema<T: schemars::JsonSchema + 'static>() -> Arc<JsonObject> {
    schema_for_output::<T>()
}

/// Tool output pairing compact readable text with typed `structuredContent` and optional links.
#[derive(Debug, Clone)]
pub struct StructuredResult<T> {
    /// Compact readable text placed in `content[0]`.
    pub text: String,
    /// Structured JSON payload placed in `structuredContent`.
    pub data: T,
    /// Optional resource links appended for clients on protocol `2025-06-18`+.
    pub links: Vec<Resource>,
}

impl<T> StructuredResult<T> {
    /// Creates a structured tool result with no resource links.
    pub fn new(text: String, data: T) -> Self {
        Self {
            text,
            data,
            links: Vec::new(),
        }
    }
}

impl<T: Serialize> IntoCallToolResult for StructuredResult<T> {
    fn into_call_tool_result(self) -> Result<CallToolResponse, ErrorData> {
        let mut res = markdown_result(self.text, self.links);
        res.structured_content = Some(serde_json::to_value(&self.data).map_err(internal_err)?);
        Ok(res.into())
    }
}

/// Builds a Markdown tool result with optional resource links and no structured output.
pub fn markdown_result(markdown: String, links: Vec<Resource>) -> CallToolResult {
    let mut content = Vec::with_capacity(1 + links.len());
    content.push(ContentBlock::text(markdown));
    content.extend(links.into_iter().map(ContentBlock::resource_link));
    CallToolResult::success(content)
}

/// Builds a resource link pointing to `rustdoc://{crate}/{version}/item/{path}`.
pub fn item_resource_link(crate_name: &CrateName, version: &CrateVersion, path: &str) -> Resource {
    let uri = format!("rustdoc://{crate_name}/{version}/item/{path}");
    Resource::new(uri, path)
        .with_title(format!("{path} ({crate_name} {version})"))
        .with_mime_type("text/markdown")
}

/// Strips `resource_link` blocks when replying to clients older than `2025-06-18`.
pub fn adapt_call_tool_response(
    mut response: CallToolResponse,
    protocol_version: Option<&ProtocolVersion>,
) -> CallToolResponse {
    let ok = protocol_version.is_some_and(|v| v.as_str() >= ProtocolVersion::V_2025_06_18.as_str());
    if !ok && let CallToolResponse::Complete(ref mut res) = response {
        res.content
            .retain(|b| !matches!(b, ContentBlock::ResourceLink(_)));
    }
    response
}

/// Structured snapshot of cached crates, shared by `rustdoc://cache` and `cache_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CacheStatus {
    /// Cached registry crates sorted by crate name.
    pub crates: Vec<CachedCrate>,
    /// Detailed entries across registry, git, and path namespaces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<CachedEntry>,
    /// Total on-disk bytes across reported entries.
    #[serde(default)]
    pub total_bytes: u64,
}

/// One cached registry crate summary inside [`CacheStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CachedCrate {
    /// Crate name on disk.
    pub name: String,
    /// Cached versions sorted newest first.
    pub versions: Vec<String>,
}

/// Detailed cached entry for a registry version, git commit, or local path slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CachedEntry {
    /// Crate or workspace name.
    pub name: String,
    /// Version or commit label.
    pub version: String,
    /// Human-readable source origin.
    pub origin: String,
    /// Total on-disk size in bytes.
    pub bytes: u64,
    /// Root-level cached feature variants.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<CachedVariant>,
    /// Cached workspace members and their variants.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<CachedMember>,
}

/// One cached feature variant inside [`CachedEntry`] or [`CachedMember`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CachedVariant {
    /// Feature label (for example `auto (effective: default)` or `axum`).
    pub label: String,
    /// Size of `docs.json` in bytes.
    pub bytes: u64,
}

/// One cached workspace member inside [`CachedEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CachedMember {
    /// Member crate name.
    pub name: String,
    /// Cached feature variants for this member.
    pub variants: Vec<CachedVariant>,
}

impl CacheStatus {
    /// Formats a compact readable summary for tool `content` text.
    pub fn to_compact_text(&self) -> String {
        if self.entries.is_empty() {
            if self.crates.is_empty() {
                return "Cache is empty.".to_owned();
            }
            let mut out = format!("Cached crates: {}", self.crates.len());
            for c in &self.crates {
                let _ = write!(out, "\n- {}: {}", c.name, c.versions.join(", "));
            }
            return out;
        }
        let n_crates = self
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect::<HashSet<_>>()
            .len();
        let mut out = format!(
            "Cache: {n_crates} crate(s), {} version(s), {}",
            self.entries.len(),
            human_bytes(self.total_bytes)
        );
        for e in &self.entries {
            let _ = write!(
                out,
                "\n\n## {} {} [{}] ({})",
                e.name,
                e.version,
                e.origin,
                human_bytes(e.bytes)
            );
            for v in &e.variants {
                let _ = write!(out, "\n- variant `{}` ({})", v.label, human_bytes(v.bytes));
            }
            for m in &e.members {
                let vs = m
                    .variants
                    .iter()
                    .map(|v| format!("`{}` ({})", v.label, human_bytes(v.bytes)))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = write!(out, "\n- member `{}`: {vs}", m.name);
            }
        }
        out
    }
}

/// Source file path from a `rustdoc://` URI: non-empty and only normal components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelativeSourcePath {
    path: PathBuf,
}

impl FromStr for RelativeSourcePath {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let path = Path::new(raw);
        let ok = !raw.is_empty()
            && !raw.contains(['\0', '\\'])
            && path.components().next().is_some()
            && path.components().all(|c| matches!(c, Component::Normal(_)));
        ok.then(|| Self {
            path: path.to_path_buf(),
        })
        .ok_or_else(|| format!("invalid source path `{raw}`"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResourceUri {
    Cache,
    Item {
        crate_name: CrateName,
        version: VersionSpec,
        path: ItemPath,
    },
    Source {
        crate_name: CrateName,
        version: VersionSpec,
        file: RelativeSourcePath,
    },
}

impl FromStr for ResourceUri {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let bad = || format!("invalid resource URI `{raw}`");
        let rest = raw.strip_prefix("rustdoc://").ok_or_else(bad)?;
        if rest == "cache" {
            return Ok(Self::Cache);
        }
        let mut p = rest.splitn(4, '/');
        let (Some(c), Some(v), Some(kind), Some(t)) = (p.next(), p.next(), p.next(), p.next())
        else {
            return Err(bad());
        };
        if c.is_empty() || v.is_empty() || t.is_empty() {
            return Err(bad());
        }
        let (crate_name, version) = (decode_parse(c)?, decode_parse(v)?);
        match kind {
            "item" => Ok(Self::Item {
                crate_name,
                version,
                path: decode_parse(t)?,
            }),
            "source" => Ok(Self::Source {
                crate_name,
                version,
                file: decode_parse(t)?,
            }),
            _ => Err(bad()),
        }
    }
}

pub(crate) fn list_resources(
    req: Option<&PaginatedRequestParams>,
) -> Result<ListResourcesResult, ErrorData> {
    reject_cursor(req)?;
    let cache = Resource::new(CACHE_RESOURCE_URI, "cache")
        .with_title("Cached Rust Crates")
        .with_description("Inventory of cached crates and versions.")
        .with_mime_type("application/json");
    Ok(ListResourcesResult::with_all_items(vec![cache])
        .with_ttl_ms(MUTABLE_VERSION_TTL_MS)
        .with_cache_scope(CacheScope::Private))
}

pub(crate) fn list_resource_templates(
    req: Option<&PaginatedRequestParams>,
) -> Result<ListResourceTemplatesResult, ErrorData> {
    reject_cursor(req)?;
    let item = ResourceTemplate::new(ITEM_RESOURCE_TEMPLATE, "crate_item")
        .with_title("Rust Crate Item Documentation")
        .with_description("Compact Markdown documentation (signature, docs, methods) for an item.")
        .with_mime_type("text/markdown");
    let source = ResourceTemplate::new(SOURCE_RESOURCE_TEMPLATE, "crate_source")
        .with_title("Rust Crate Source File")
        .with_description("Cached source file for a crate version.")
        .with_mime_type("text/x-rust");
    Ok(
        ListResourceTemplatesResult::with_all_items(vec![item, source])
            .with_ttl_ms(IMMUTABLE_TTL_MS)
            .with_cache_scope(CacheScope::Public),
    )
}

pub(crate) async fn read_resource(
    server: &McpServer,
    uri: String,
) -> Result<ReadResourceResult, ErrorData> {
    let (text, mime, ttl, scope) = match uri.parse::<ResourceUri>().map_err(invalid_err)? {
        ResourceUri::Cache => {
            let root = server.cache().root().to_path_buf();
            let status = blocking(move || scan_cache_sync(&root, None)).await?;
            let json = serde_json::to_string(&status).map_err(internal_err)?;
            (json, "application/json", 0, CacheScope::Private)
        }
        ResourceUri::Item {
            crate_name,
            version,
            path,
        } => {
            let params = GetItemParams {
                crate_name: crate_name.as_str().to_owned(),
                version: Some(version.to_string()),
                path: Some(path.to_string()),
                items: None,
                include: None,
                context_lines: None,
                source: None,
                member: None,
                features: None,
                no_default_features: None,
                all_features: None,
            };
            let md = server
                .lookup_item(params)
                .await
                .map_err(tool_to_resource_err)?;
            (
                md,
                "text/markdown",
                version_ttl(&version),
                CacheScope::Public,
            )
        }
        ResourceUri::Source {
            crate_name,
            version,
            file,
        } => {
            let resolved = server
                .resolve_crate(&crate_name, &version)
                .await
                .map_err(tool_to_resource_err)?;
            let root = server.cache().root().to_path_buf();
            let (src, mime) = blocking(move || {
                load_source_sync(&root, &resolved.name, &resolved.version, &file.path)
            })
            .await??;
            (src, mime, version_ttl(&version), CacheScope::Public)
        }
    };
    let contents = ResourceContents::text(text, uri).with_mime_type(mime);
    Ok(ReadResourceResult::new(vec![contents])
        .with_ttl_ms(ttl)
        .with_cache_scope(scope))
}

pub(crate) async fn complete(
    cache: &DocsCache,
    req: CompleteRequestParams,
) -> Result<CompleteResult, ErrorData> {
    let is_item = match &req.r#ref {
        Reference::Resource(r) if r.uri == ITEM_RESOURCE_TEMPLATE => true,
        Reference::Resource(r) if r.uri == SOURCE_RESOURCE_TEMPLATE => false,
        Reference::Resource(_) | Reference::Prompt(_) | _ => {
            return Err(invalid_err("unsupported completion reference"));
        }
    };
    let root = cache.root().to_path_buf();
    let prefix = req.argument.value.as_str();
    let ctx = |k: &str| req.context.as_ref()?.get_argument(k).map(String::as_str);

    let mut values: Vec<String> = match req.argument.name.as_str() {
        "crate" => {
            let p = prefix.to_ascii_lowercase().replace('_', "-");
            blocking(move || {
                sorted_subdirs(&root.join("crates"))
                    .into_iter()
                    .filter(|(name, path)| {
                        name.parse::<CrateName>()
                            .is_ok_and(|parsed| parsed.normalized_key().starts_with(&p))
                            && !cached_versions_in(path).is_empty()
                    })
                    .map(|(name, _)| name)
                    .collect()
            })
            .await?
        }
        "version" => match ctx("crate").and_then(|s| s.parse::<CrateName>().ok()) {
            Some(name) => {
                let vers = blocking(move || {
                    crate::cache::find_package_cache_dir(&root, &name)
                        .map(|dir| cached_versions_in(&root.join("crates").join(dir.as_str())))
                        .unwrap_or_default()
                })
                .await?;
                vers.into_iter()
                    .map(|v| v.to_string())
                    .filter(|v| v.starts_with(prefix))
                    .collect()
            }
            None => Vec::new(),
        },
        "path" if is_item => complete_item_paths(cache, ctx("crate"), ctx("version"), prefix).await,
        _ => Vec::new(),
    };
    let (total, has_more) = (
        u32::try_from(values.len()).ok(),
        values.len() > CompletionInfo::MAX_VALUES,
    );
    values.truncate(CompletionInfo::MAX_VALUES);
    Ok(CompleteResult::new(
        CompletionInfo::with_pagination(values, total, has_more).unwrap_or_default(),
    ))
}

async fn complete_item_paths(
    cache: &DocsCache,
    raw_crate: Option<&str>,
    raw_ver: Option<&str>,
    prefix: &str,
) -> Vec<String> {
    let Some(name) = raw_crate.and_then(|s| s.parse::<CrateName>().ok()) else {
        return Vec::new();
    };
    let Ok(spec) = raw_ver.map_or(Ok(VersionSpec::Latest), str::parse::<VersionSpec>) else {
        return Vec::new();
    };
    // Complete from the same version and docs that the item resource read loads.
    let Ok(Some(resolved)) = cache
        .find_cached_crate(&name, &spec, CachedDocs::Readable)
        .await
    else {
        return Vec::new();
    };
    let slot = CacheSlot::registry(resolved.name, resolved.version);
    let dir = cache.slot_dir(&slot);
    let variant = match blocking(move || ReadableDocs::in_dir(&dir)).await {
        Ok(ReadableDocs::Automatic) => None,
        Ok(ReadableDocs::Variant(key)) => Some(key),
        Ok(ReadableDocs::Ambiguous(_) | ReadableDocs::Missing) | Err(_) => return Vec::new(),
    };
    let Some(krate) = cache.get_cached_slot(&slot, None, variant.as_deref()).await else {
        return Vec::new();
    };
    let p = prefix.to_ascii_lowercase();
    let mut out = BTreeSet::new();
    for s in krate
        .paths
        .values()
        .filter(|s| s.crate_id == LOCAL_CRATE_ID && !s.path.is_empty())
    {
        let full = s.path.join("::");
        let tail = full.split_once("::").map_or("", |(_, rest)| rest);
        if p.is_empty()
            || full.to_ascii_lowercase().starts_with(&p)
            || tail.to_ascii_lowercase().starts_with(&p)
        {
            out.insert(full);
        }
    }
    out.into_iter().collect()
}

fn version_ttl(spec: &VersionSpec) -> u64 {
    match spec {
        VersionSpec::Exact(_) => IMMUTABLE_TTL_MS,
        VersionSpec::Latest | VersionSpec::Req(_) => MUTABLE_VERSION_TTL_MS,
    }
}

fn tool_to_resource_err(err: ToolError) -> ErrorData {
    match &err {
        ToolError::Domain(_) => invalid_err(err),
        ToolError::Query(_) => ErrorData::resource_not_found(err.to_string(), None),
        ToolError::Source(src) => match src {
            SourceError::CrateNotFound { crate_name: _ }
            | SourceError::VersionNotFound {
                crate_name: _,
                spec: _,
            }
            | SourceError::VersionYanked {
                crate_name: _,
                spec: _,
            }
            | SourceError::DocsRsUnavailable {
                crate_name: _,
                version: _,
            } => ErrorData::resource_not_found(err.to_string(), None),
            SourceError::HttpClientInit(_)
            | SourceError::HttpRequest { url: _, source: _ }
            | SourceError::HttpStatus { url: _, status: _ }
            | SourceError::ResponseTooLarge {
                url: _,
                limit_bytes: _,
            } => internal_err(err),
        },
        ToolError::Cache(_) => internal_err(err),
        ToolError::Search(_) => invalid_err(err),
        ToolError::SourceRead(src_err) => match src_err {
            SourceReadError::UnsafeSpanPath { filename: _ }
            | SourceReadError::FileTooLarge {
                filename: _,
                limit_bytes: _,
            } => invalid_err(err),
            SourceReadError::MissingSpan | SourceReadError::Unavailable { reason: _ } => {
                ErrorData::resource_not_found(err.to_string(), None)
            }
            SourceReadError::Io { path: _, source: _ } => internal_err(err),
        },
        ToolError::SourceLoad(_) => invalid_err(err),
        ToolError::TaskJoin(_) => internal_err(err),
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ErrorData> {
    tokio::task::spawn_blocking(f).await.map_err(internal_err)
}

fn invalid_err(msg: impl Display) -> ErrorData {
    ErrorData::invalid_params(msg.to_string(), None)
}

fn internal_err(msg: impl Display) -> ErrorData {
    ErrorData::internal_error(msg.to_string(), None)
}

fn dir_entries(dir: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(dir).into_iter().flatten().flatten()
}

pub(crate) fn sorted_subdirs(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out: Vec<_> = dir_entries(dir)
        .filter(|e| e.file_type().ok().is_some_and(|ft| ft.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok().map(|n| (n, e.path())))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

pub(crate) fn dir_size(path: &Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(path) else {
        return 0;
    };
    if m.is_file() {
        return m.len();
    }
    if !m.is_dir() {
        return 0;
    }
    dir_entries(path).map(|e| dir_size(&e.path())).sum()
}

pub(crate) fn human_bytes(bytes: u64) -> String {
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

fn name_allowed(allowed: Option<&HashSet<String>>, name: &str) -> bool {
    allowed.is_none_or(|set| {
        name.parse::<CrateName>()
            .is_ok_and(|parsed| set.contains(&parsed.normalized_key()))
    })
}

pub(crate) fn scan_cache_sync(cache_root: &Path, allowed: Option<&HashSet<String>>) -> CacheStatus {
    let mut crates = Vec::new();
    let mut raw_entries: Vec<(String, String, PathBuf)> = Vec::new();

    let crates_dir = cache_root.join("crates");
    for (name, path) in sorted_subdirs(&crates_dir) {
        if name.parse::<CrateName>().is_err() {
            continue;
        }
        let versions: Vec<String> = cached_versions_in(&path)
            .into_iter()
            .map(|v| v.to_string())
            .collect();
        if !versions.is_empty() && name_allowed(allowed, &name) {
            crates.push(CachedCrate {
                name: name.clone(),
                versions,
            });
        }
        for (ver, ver_dir) in sorted_subdirs(&path) {
            raw_entries.push((name.clone(), ver, ver_dir));
        }
    }
    let push_slot =
        |raw_entries: &mut Vec<_>, default_name: &str, fallback_ver: String, slot_dir: PathBuf| {
            let meta = read_json::<CrateMetadata>(&slot_dir.join("source.json"));
            let name = meta
                .as_ref()
                .and_then(|m| m.crate_name.clone())
                .unwrap_or_else(|| default_name.into());
            let ver = meta.and_then(|m| m.version).unwrap_or(fallback_ver);
            raw_entries.push((name, ver, slot_dir));
        };
    for (_, url_dir) in sorted_subdirs(&cache_root.join("git")) {
        for (commit, slot_dir) in sorted_subdirs(&url_dir) {
            push_slot(&mut raw_entries, "git", commit, slot_dir);
        }
    }
    for (hash, slot_dir) in sorted_subdirs(&cache_root.join("path")) {
        push_slot(&mut raw_entries, "path", hash, slot_dir);
    }

    raw_entries.retain(|(n, _, _)| name_allowed(allowed, n));
    raw_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    for (name, version, dir) in raw_entries {
        let variants = scan_variants(&dir);
        let members: Vec<CachedMember> = sorted_subdirs(&dir.join("members"))
            .into_iter()
            .filter_map(|(m, mp)| {
                let v = scan_variants(&mp);
                (!v.is_empty()).then_some(CachedMember {
                    name: m,
                    variants: v,
                })
            })
            .collect();
        if variants.is_empty() && members.is_empty() {
            continue;
        }
        let bytes = dir_size(&dir);
        total_bytes = total_bytes.saturating_add(bytes);
        let fallback = if dir.starts_with(&crates_dir) {
            "docs.rs"
        } else {
            "cached"
        };
        let origin = read_json::<CrateMetadata>(&dir.join("source.json"))
            .map_or_else(|| fallback.to_owned(), |m| m.origin.to_string());
        entries.push(CachedEntry {
            name,
            version,
            origin,
            bytes,
            variants,
            members,
        });
    }
    crates.sort_by(|a, b| a.name.cmp(&b.name));
    CacheStatus {
        crates,
        entries,
        total_bytes,
    }
}

fn scan_variants(base: &Path) -> Vec<CachedVariant> {
    let mut out = Vec::new();
    let check = |json: &Path, fallback: &str| {
        let bytes = fs::metadata(json).ok().filter(fs::Metadata::is_file)?.len();
        let label = match json
            .parent()
            .and_then(|p| read_json::<VariantMetadata>(&p.join("variant.json")))
        {
            Some(vm) if vm.requested == vm.effective => vm.requested.to_string(),
            Some(vm) => format!("{} (effective: {})", vm.requested, vm.effective),
            None => fallback.to_owned(),
        };
        Some(CachedVariant { label, bytes })
    };
    if let Some(v) = check(&base.join("docs.json"), "auto") {
        out.push(v);
    }
    for (dir_name, dir_path) in sorted_subdirs(&base.join("variants")) {
        if let Some(v) = check(&dir_path.join("docs.json"), &dir_name) {
            out.push(v);
        }
    }
    out.sort_by(|a, b| a.label.cmp(&b.label));
    out
}

fn cached_versions_in(crate_dir: &Path) -> Vec<Version> {
    let mut vers: Vec<Version> = dir_entries(crate_dir)
        .filter(|e| CachedDocs::Any.is_cached_in(&e.path()) || e.path().join("source").is_dir())
        .filter_map(|e| Version::parse(&e.file_name().into_string().ok()?).ok())
        .collect();
    vers.sort_by(|a, b| b.cmp(a));
    vers
}

fn load_source_sync(
    cache_root: &Path,
    crate_name: &CrateName,
    version: &CrateVersion,
    rel_file: &Path,
) -> Result<(String, &'static str), ErrorData> {
    let roots = source::candidate_source_roots(cache_root, crate_name, version);
    let text =
        source::read_source_file(&roots, rel_file, crate_name, version).map_err(
            |err| match err {
                SourceReadError::UnsafeSpanPath { filename: _ }
                | SourceReadError::FileTooLarge {
                    filename: _,
                    limit_bytes: _,
                } => invalid_err(err),
                SourceReadError::MissingSpan | SourceReadError::Unavailable { reason: _ } => {
                    ErrorData::resource_not_found(err.to_string(), None)
                }
                SourceReadError::Io { path: _, source }
                    if source.kind() == std::io::ErrorKind::InvalidData =>
                {
                    invalid_err(source)
                }
                SourceReadError::Io { path: _, source } => internal_err(source),
            },
        )?;
    let mime = match rel_file.extension().and_then(|e| e.to_str()) {
        Some("rs") => "text/x-rust",
        Some("toml") => "text/toml",
        Some("md") => "text/markdown",
        _ => "text/plain",
    };
    Ok((text, mime))
}

fn decode_parse<T: FromStr>(raw: &str) -> Result<T, String>
where
    T::Err: Display,
{
    let (bytes, mut out, mut i) = (raw.as_bytes(), Vec::with_capacity(raw.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = raw
                .get(i + 1..i + 3)
                .ok_or_else(|| format!("bad `%` in `{raw}`"))?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| format!("bad `%` in `{raw}`"))?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded =
        String::from_utf8(out).map_err(|_| format!("non-UTF-8 percent-encoding in `{raw}`"))?;
    decoded.parse().map_err(|e: T::Err| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_instructions_teach_six_tools_in_at_most_three_lines() {
        assert!(SERVER_INSTRUCTIONS.lines().count() <= 3);
        for spec in TOOL_SPECS {
            assert!(
                SERVER_INSTRUCTIONS.contains(spec.name),
                "missing `{}`",
                spec.name
            );
        }
    }

    #[test]
    fn tool_specs_match_mcp_md_table() {
        let expected = [
            ("cache_crate", [false, false, true, true], false),
            ("remove_crate", [false, true, true, false], false),
            ("cache_status", [true, false, true, false], true),
            ("crate_overview", [true, false, true, true], true),
            ("search_items", [true, false, true, true], true),
            ("get_item", [true, false, true, true], false),
        ];
        assert_eq!(TOOL_SPECS.len(), expected.len());
        for (name, hints, structured) in expected {
            let spec = TOOL_SPECS.iter().find(|s| s.name == name).unwrap();
            assert!(!spec.title.is_empty());
            assert_eq!(spec.hints, hints, "{name} hints");
            assert_eq!(spec.structured_output, structured, "{name} structured");
        }
    }

    #[test]
    fn resource_uri_parsing_and_traversal_rejection() {
        assert_eq!(
            "rustdoc://cache".parse::<ResourceUri>().unwrap(),
            ResourceUri::Cache
        );
        assert!(matches!(
            "rustdoc://serde/1.0.219/item/serde%3A%3Ade%3A%3ADeserialize"
                .parse::<ResourceUri>()
                .unwrap(),
            ResourceUri::Item {
                crate_name: _,
                version: _,
                path: _
            }
        ));
        assert!(matches!(
            "rustdoc://serde/1.0.219/source/src/de/mod.rs"
                .parse::<ResourceUri>()
                .unwrap(),
            ResourceUri::Source {
                crate_name: _,
                version: _,
                file: _
            }
        ));
        for bad in [
            "https://example.com",
            "rustdoc://",
            "rustdoc://serde/1.0.219/unknown/foo",
            "rustdoc://serde/1.0.219/source/../Cargo.toml",
            "rustdoc://serde/1.0.219/source/%2e%2e/Cargo.toml",
            "rustdoc://serde/1.0.219/source//etc/passwd",
            "rustdoc://serde/1.0.219/source/src%5Clib.rs",
            "rustdoc://serde/1.0.219/source/",
            "rustdoc://serde/1.0.219/source/%00",
            "rustdoc://serde/1.0.219/source/.",
            "rustdoc://serde/1.0.219/source/./src/lib.rs",
            "rustdoc://../escape/1.0.0/item/Foo",
        ] {
            assert!(
                bad.parse::<ResourceUri>().is_err(),
                "expected error for `{bad}`"
            );
        }
    }

    #[test]
    fn source_read_errors_map_to_error_codes_per_path() {
        use rmcp::model::ErrorCode;
        use std::io::{Error, ErrorKind};

        // Tool errors keep every I/O failure internal.
        let io = |kind| SourceReadError::Io {
            path: PathBuf::from("src/lib.rs"),
            source: Arc::new(Error::from(kind)),
        };
        for (err, code) in [
            (
                SourceReadError::UnsafeSpanPath {
                    filename: "../x".into(),
                },
                ErrorCode::INVALID_PARAMS,
            ),
            (
                SourceReadError::FileTooLarge {
                    filename: "x".into(),
                    limit_bytes: 1,
                },
                ErrorCode::INVALID_PARAMS,
            ),
            (SourceReadError::MissingSpan, ErrorCode::RESOURCE_NOT_FOUND),
            (
                SourceReadError::Unavailable {
                    reason: "gone".into(),
                },
                ErrorCode::RESOURCE_NOT_FOUND,
            ),
            (io(ErrorKind::InvalidData), ErrorCode::INTERNAL_ERROR),
            (io(ErrorKind::PermissionDenied), ErrorCode::INTERNAL_ERROR),
        ] {
            let label = err.to_string();
            assert_eq!(
                tool_to_resource_err(ToolError::SourceRead(err)).code,
                code,
                "{label}"
            );
        }

        // Source resources split invalid UTF-8 from other I/O and never echo host paths.
        let dir = tempfile::TempDir::new().unwrap();
        let name: CrateName = "rdm-error-map-probe".parse().unwrap();
        let version = CrateVersion::new("0.0.1".parse().unwrap());
        let src = dir
            .path()
            .join("crates/rdm-error-map-probe/0.0.1/source/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("bad.rs"), [0xff, 0xfe]).unwrap();
        for (rel, code) in [
            ("src/bad.rs", ErrorCode::INVALID_PARAMS),
            ("src/bad.rs/x", ErrorCode::INTERNAL_ERROR),
            ("src/missing.rs", ErrorCode::RESOURCE_NOT_FOUND),
        ] {
            let err = load_source_sync(dir.path(), &name, &version, Path::new(rel)).unwrap_err();
            assert_eq!(err.code, code, "{rel}: {}", err.message);
            assert!(
                !err.message.contains(&*dir.path().to_string_lossy()),
                "{rel} leaked a host path: {}",
                err.message
            );
        }
    }

    #[test]
    fn structured_result_pairs_compact_text_with_json_and_gates_resource_links() {
        let status = CacheStatus {
            crates: vec![CachedCrate {
                name: "semver".to_owned(),
                versions: vec!["1.0.28".to_owned()],
            }],
            entries: Vec::new(),
            total_bytes: 0,
        };
        let resp = StructuredResult {
            text: status.to_compact_text(),
            data: status.clone(),
            links: vec![Resource::new(CACHE_RESOURCE_URI, "cache")],
        }
        .into_call_tool_result()
        .unwrap();

        let CallToolResponse::Complete(modern) =
            adapt_call_tool_response(resp.clone(), Some(&ProtocolVersion::V_2025_06_18))
        else {
            panic!("expected complete tool result");
        };
        assert_eq!(modern.content.len(), 2);
        assert!(
            modern.content[0]
                .as_text()
                .unwrap()
                .text
                .contains("semver: 1.0.28")
        );
        assert!(modern.content[1].as_resource_link().is_some());
        assert_eq!(
            modern.structured_content,
            Some(serde_json::to_value(&status).unwrap())
        );

        let CallToolResponse::Complete(legacy) =
            adapt_call_tool_response(resp, Some(&ProtocolVersion::V_2024_11_05))
        else {
            panic!("expected complete tool result");
        };
        assert_eq!(legacy.content.len(), 1);
        assert!(legacy.content[0].as_resource_link().is_none());

        let schema = output_schema::<CacheStatus>();
        assert_eq!(schema.get("type").and_then(|v| v.as_str()), Some("object"));
        assert!(
            schema
                .get("properties")
                .and_then(|v| v.get("crates"))
                .is_some()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn crate_completion_lists_matching_crate_dirs_without_scanning_trees() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::time::Duration;

        let dir = tempfile::TempDir::new().unwrap();
        // Only `semver` passes every filter: `sem bad` is no crate name, `semverx` has no
        // cached version, and `other` does not match the prefix.
        for cached in ["semver", "sem bad", "other"] {
            let docs = dir
                .path()
                .join("crates")
                .join(cached)
                .join("1.0.28/docs.json");
            fs::create_dir_all(docs.parent().unwrap()).unwrap();
            fs::write(docs, b"{}").unwrap();
        }
        fs::create_dir_all(dir.path().join("crates/semverx")).unwrap();
        let ver_dir = dir.path().join("crates/semver/1.0.28");

        // A FIFO at `source.json` blocks if completion invokes `scan_cache_sync`.
        let fifo = ver_dir.join("source.json");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path string.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let cache = DocsCache::new(dir.path().to_path_buf(), crate::cache::DEFAULT_LRU_CAPACITY);
        let req: CompleteRequestParams = serde_json::from_value(serde_json::json!({
            "ref": { "type": "ref/resource", "uri": ITEM_RESOURCE_TEMPLATE },
            "argument": { "name": "crate", "value": "sem" }
        }))
        .unwrap();

        // A regression blocks on the FIFO forever; the timeout only turns that hang into a failure.
        let outcome = tokio::time::timeout(Duration::from_secs(10), complete(&cache, req)).await;
        if outcome.is_err() {
            // Unblock the lingering reader before failing so the runtime can exit cleanly.
            let _ = fs::OpenOptions::new().write(true).open(&fifo);
            panic!("crate completion walked full cache tree instead of listing crate dirs only");
        }
        let res = outcome.unwrap().unwrap();
        assert_eq!(res.completion.values, vec!["semver".to_owned()]);
    }
}
