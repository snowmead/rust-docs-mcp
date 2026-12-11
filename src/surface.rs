//! MCP surface metadata, structured output helpers, resources, and completions.

use crate::cache::{CacheError, DocsCache};
use crate::docs_rs::SourceError;
use crate::domain::{CrateName, CrateVersion, ItemPath, VersionSpec};
use crate::mcp::{GetItemParams, McpServer, ToolError};
use crate::rustdoc::LOCAL_CRATE_ID;
use crate::source::SourceReadError;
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
use std::collections::BTreeSet;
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
const MAX_SOURCE_FILE_BYTES: u64 = 4 * 1024 * 1024;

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
    /// Cached crates sorted by crate name.
    pub crates: Vec<CachedCrate>,
}

/// One cached crate entry inside [`CacheStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CachedCrate {
    /// Crate name on disk.
    pub name: String,
    /// Cached versions sorted newest first.
    pub versions: Vec<String>,
}

impl CacheStatus {
    /// Formats a compact readable summary for tool `content` text.
    pub fn to_compact_text(&self) -> String {
        if self.crates.is_empty() {
            return "Cache is empty (0 crates).".to_owned();
        }
        let mut out = format!("Cached crates: {}", self.crates.len());
        for c in &self.crates {
            let _ = write!(out, "\n- {}: {}", c.name, c.versions.join(", "));
        }
        out
    }
}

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
            let status = blocking(move || scan_cache_sync(&root)).await?;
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
            let ver = server
                .resolve_version(&crate_name, &version)
                .await
                .map_err(tool_to_resource_err)?;
            let root = server.cache().root().to_path_buf();
            let (src, mime) =
                blocking(move || load_source_sync(&root, &crate_name, &ver, &file.path)).await??;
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
            let p = prefix.to_ascii_lowercase();
            let crates = blocking(move || scan_cache_sync(&root).crates).await?;
            crates
                .into_iter()
                .map(|c| c.name)
                .filter(|n| n.to_ascii_lowercase().starts_with(&p))
                .collect()
        }
        "version" => match ctx("crate").and_then(|s| s.parse::<CrateName>().ok()) {
            Some(name) => {
                let dir = root.join("crates").join(name.as_str());
                let vers = blocking(move || cached_versions_in(&dir)).await?;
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
    let dir = cache.root().join("crates").join(name.as_str());
    let Ok(Some(ver)) = blocking(move || {
        let picked = spec.select(&cached_versions_in(&dir))?;
        dir.join(picked.to_string())
            .join("docs.json")
            .is_file()
            .then_some(picked)
    })
    .await
    else {
        return Vec::new();
    };
    let not_found = || async {
        Err(CacheError::Io {
            path: PathBuf::new(),
            source: std::io::ErrorKind::NotFound.into(),
        })
    };
    let Ok(krate) = cache
        .get_or_load::<CacheError, _, _>(&name, &ver, not_found)
        .await
    else {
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
            | SourceError::DocsRsUnavailable {
                crate_name: _,
                version: _,
            } => ErrorData::resource_not_found(err.to_string(), None),
            SourceError::HttpClientInit(_)
            | SourceError::HttpRequest { url: _, source: _ }
            | SourceError::HttpStatus { url: _, status: _ } => internal_err(err),
        },
        ToolError::Cache(_) => internal_err(err),
        ToolError::Search(_) => invalid_err(err),
        ToolError::SourceRead(src_err) => match src_err {
            SourceReadError::UnsafeSpanPath { filename: _ } => invalid_err(err),
            SourceReadError::MissingSpan | SourceReadError::Unavailable { reason: _ } => {
                ErrorData::resource_not_found(err.to_string(), None)
            }
            SourceReadError::Io { path: _, source: _ } => internal_err(err),
        },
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

fn scan_cache_sync(cache_root: &Path) -> CacheStatus {
    let mut crates = Vec::new();
    for entry in dir_entries(&cache_root.join("crates")) {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.parse::<CrateName>().is_err() || !entry.path().is_dir() {
            continue;
        }
        let versions: Vec<String> = cached_versions_in(&entry.path())
            .into_iter()
            .map(|v| v.to_string())
            .collect();
        if !versions.is_empty() {
            crates.push(CachedCrate { name, versions });
        }
    }
    crates.sort_by(|a, b| a.name.cmp(&b.name));
    CacheStatus { crates }
}

fn cached_versions_in(crate_dir: &Path) -> Vec<Version> {
    let mut vers: Vec<Version> = dir_entries(crate_dir)
        .filter(|e| e.path().join("docs.json").is_file() || e.path().join("source").is_dir())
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
    let ver = version.to_string();
    let mut roots = vec![
        cache_root
            .join("crates")
            .join(crate_name.as_str())
            .join(&ver)
            .join("source"),
    ];
    let cargo = std::env::var_os("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| etcetera::home_dir().ok().map(|h| h.join(".cargo")));
    if let Some(reg) = cargo.map(|h| h.join("registry/src")) {
        let dir = format!("{crate_name}-{ver}");
        roots.extend(dir_entries(&reg).map(|e| e.path().join(&dir)));
    }
    for root in roots {
        let Ok(croot) = fs::canonicalize(&root) else {
            continue;
        };
        let cfile = match fs::canonicalize(root.join(rel_file)) {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(internal_err(e)),
        };
        if !cfile.starts_with(&croot) {
            return Err(invalid_err("source path escapes crate source root"));
        }
        let meta = fs::metadata(&cfile).map_err(internal_err)?;
        if !meta.is_file() {
            continue;
        }
        if meta.len() > MAX_SOURCE_FILE_BYTES {
            return Err(invalid_err("source file exceeds 4 MiB limit"));
        }
        let mime = match rel_file.extension().and_then(|e| e.to_str()) {
            Some("rs") => "text/x-rust",
            Some("toml") => "text/toml",
            Some("md") => "text/markdown",
            _ => "text/plain",
        };
        return Ok((fs::read_to_string(&cfile).map_err(invalid_err)?, mime));
    }
    let msg = format!(
        "source `{}` not found for `{crate_name}` {ver}",
        rel_file.display()
    );
    Err(ErrorData::resource_not_found(msg, None))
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
            "rustdoc://../escape/1.0.0/item/Foo",
        ] {
            assert!(
                bad.parse::<ResourceUri>().is_err(),
                "expected error for `{bad}`"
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
}
