//! MCP stdio server built on `rmcp 3.13`.

use crate::cache::{
    CacheError, CacheSlot, CachedDocs, DEFAULT_LRU_CAPACITY, DocsCache, ReadableDocs,
};
use crate::cache_tools::{
    self, CacheCrateParams, CacheStatusParams, RemoveCrateParams, SourceParam,
};
use crate::docs_rs::{DocsRsClient, SourceError};
use crate::domain::{CrateName, CrateVersion, DomainError, VersionSpec};
use crate::query::{self, IncludeSection, ItemSelector, QueryError};
use crate::rustdoc::Crate;
use crate::search::{
    self, DEFAULT_SEARCH_LIMIT, SearchCache, SearchError, SearchItemsParams, SearchQuery,
};
use crate::source::{
    self, DEFAULT_CONTEXT_LINES, MAX_CONTEXT_LINES, SourceReadError, SourceReader,
};
use crate::sources::{self, FeatureOptions, Source, SourceLoadError, VariantMetadata, read_json};
use crate::surface;
use rmcp::ErrorData;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams,
    CompleteRequestParams, CompleteResult, GetTaskParams, GetTaskResult, Implementation,
    ListResourceTemplatesResult, ListResourcesResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities, ServerConfig,
    UpdateTaskParams,
};
use rmcp::service::{RequestContext, RoleServer, ServerInitializeError};
use rmcp::task_manager::TaskManager;
use rmcp::{ServerHandler, ServiceExt as _, schemars, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use thiserror::Error;

/// Maximum number of item targets accepted in a single batch `get_item` call.
pub const MAX_BATCH_ITEMS: usize = 25;

/// Errors returned while running the MCP stdio server.
#[derive(Debug, Error)]
pub enum McpError {
    /// Failed to initialize the MCP transport/session.
    #[error("failed to start MCP server: {0}")]
    Initialize(#[from] Box<ServerInitializeError>),
    /// Server task terminated with an error.
    #[error("MCP server task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
}

/// Errors produced while executing a documentation tool call.
#[derive(Debug, Error)]
pub enum ToolError {
    /// Invalid caller input (crate name, version spec, or item path).
    #[error(transparent)]
    Domain(#[from] DomainError),
    /// Version resolution or docs.rs fetch failed.
    #[error(transparent)]
    Source(#[from] SourceError),
    /// Disk or memory cache failure.
    #[error(transparent)]
    Cache(#[from] CacheError),
    /// Item lookup failed inside the parsed crate.
    #[error(transparent)]
    Query(#[from] QueryError),
    /// Search parameter validation failed.
    #[error(transparent)]
    Search(#[from] SearchError),
    /// Source file lookup or reading failed.
    #[error(transparent)]
    SourceRead(#[from] SourceReadError),
    /// Explicit Git or Path source lookup failed.
    #[error(transparent)]
    SourceLoad(#[from] SourceLoadError),
    /// Blocking worker task failed.
    #[error("background task failed: {0}")]
    TaskJoin(#[from] tokio::task::JoinError),
}

/// Wire parameters for the `get_item` tool (shared by MCP and CLI `call`).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct GetItemParams {
    /// Crate name (for example `"serde"`).
    #[serde(rename = "crate")]
    pub crate_name: String,
    /// Exact version (`"1.0.219"`), semver requirement (`"^1.0"`), or `"latest"` (default: `"latest"`).
    pub version: Option<String>,
    /// Rust item path (for example `"serde::de::Deserialize"`) or item ID (`"75"` / `"#75"`). Mutually exclusive with `items`.
    pub path: Option<String>,
    /// Batch of Rust item paths or item IDs to look up in one call (max: `25`). Mutually exclusive with `path`.
    pub items: Option<Vec<String>>,
    /// Sections to include (`"signature"`, `"docs"`, `"methods"`, `"source"`). Defaults to `["signature", "docs", "methods"]`.
    pub include: Option<Vec<IncludeSection>>,
    /// Extra context lines before and after the item when `"source"` is included (default: `3`, max: `50`).
    pub context_lines: Option<usize>,
    /// Optional explicit source (`registry`, `git`, or `path`) to address cached Git or Path entries.
    #[serde(default)]
    pub source: Option<SourceParam>,
    /// Optional workspace member name when reading a multi-crate Git or Path workspace.
    #[serde(default)]
    pub member: Option<String>,
    /// Explicit Cargo features matching a `cache_crate` feature build.
    #[serde(default)]
    pub features: Option<Vec<String>>,
    /// Disable default features (`--no-default-features`), matching a `cache_crate` build.
    #[serde(default)]
    pub no_default_features: Option<bool>,
    /// Enable all features (`--all-features`), matching a `cache_crate` build.
    #[serde(default)]
    pub all_features: Option<bool>,
}

/// MCP `ServerHandler` exposing the `rust-docs-mcp` tools.
#[derive(Clone)]
pub struct McpServer {
    cache: Arc<DocsCache>,
    search: Arc<SearchCache>,
    source: DocsRsClient,
    tasks: TaskManager,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl McpServer {
    /// Creates an MCP server backed by `cache` and `source`.
    pub fn new(cache: DocsCache, source: DocsRsClient) -> Self {
        let mut tool_router = Self::tool_router();
        surface::apply_tool_metadata(&mut tool_router);
        Self {
            cache: Arc::new(cache),
            search: Arc::new(SearchCache::new(DEFAULT_LRU_CAPACITY)),
            source,
            tasks: TaskManager::new(),
            tool_router,
        }
    }

    /// Look up one or more Rust items by path or item ID and return compact Markdown with signature, docs, methods, and optional source.
    #[tool]
    pub async fn get_item(
        &self,
        Parameters(params): Parameters<GetItemParams>,
    ) -> Result<CallToolResult, String> {
        let rendered = self
            .resolve_and_render_items(params)
            .await
            .map_err(|err| err.to_string())?;
        let links = rendered
            .canonical_paths
            .iter()
            .map(|path| surface::item_resource_link(&rendered.crate_name, &rendered.version, path))
            .collect();
        Ok(surface::markdown_result(rendered.markdown, links))
    }

    /// Get a compact crate overview with its module tree (`structure`), `features`, direct `deps`, and local dependency `tree`.
    #[tool]
    pub async fn crate_overview(
        &self,
        Parameters(params): Parameters<crate::overview::CrateOverviewParams>,
    ) -> Result<surface::StructuredResult<crate::overview::CrateOverviewOutput>, String> {
        let (text, data) =
            crate::overview::crate_overview_structured(&self.cache, &self.source, params).await?;
        Ok(surface::StructuredResult {
            text,
            data,
            links: Vec::new(),
        })
    }

    /// Search or browse items in a crate using an in-memory fuzzy/exact index; caches crates.io misses on first use.
    #[tool]
    pub async fn search_items(
        &self,
        Parameters(params): Parameters<SearchItemsParams>,
    ) -> Result<surface::StructuredResult<search::SearchOutput>, String> {
        let (text, data) = self
            .run_search_structured(params)
            .await
            .map_err(|e| e.to_string())?;
        Ok(surface::StructuredResult {
            text,
            data,
            links: Vec::new(),
        })
    }

    /// Cache rustdoc JSON for a crates.io crate, Git repository, or local path (with optional workspace members and Cargo features). Explicit features, Git, and path sources build locally with nightly `cargo rustdoc`, which runs the crate's build code.
    #[tool]
    pub async fn cache_crate(
        &self,
        Parameters(params): Parameters<CacheCrateParams>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResponse {
        cache_tools::handle_cache_crate(
            Arc::clone(&self.cache),
            self.source.clone(),
            &self.tasks,
            params,
            context,
        )
        .await
    }

    /// Remove a cached crate version (or all versions of a crate) from disk and memory.
    #[tool]
    pub async fn remove_crate(
        &self,
        Parameters(params): Parameters<RemoveCrateParams>,
    ) -> Result<String, String> {
        cache_tools::remove_crate(&self.cache, params)
            .await
            .map_err(|err| cache_tools::format_error_chain(&err))
    }

    /// Inspect cached crates, versions, feature variants, workspace members, and disk sizes.
    #[tool]
    pub async fn cache_status(
        &self,
        Parameters(params): Parameters<CacheStatusParams>,
    ) -> Result<surface::StructuredResult<surface::CacheStatus>, String> {
        let data = cache_tools::cache_status(&self.cache, params)
            .await
            .map_err(|err| cache_tools::format_error_chain(&err))?;
        Ok(surface::StructuredResult {
            text: data.to_compact_text(),
            data,
            links: Vec::new(),
        })
    }
}

/// Raw caller feature flags shared by `get_item`, `search_items`, and `crate_overview`.
#[derive(Debug, Default)]
pub(crate) struct FeatureFlags {
    pub(crate) features: Option<Vec<String>>,
    pub(crate) no_default_features: Option<bool>,
    pub(crate) all_features: Option<bool>,
}

/// Validated crate target resolved to a concrete version and cache slot.
pub(crate) struct CrateTarget {
    pub(crate) name: CrateName,
    pub(crate) version: CrateVersion,
    pub(crate) slot: CacheSlot,
    pub(crate) member: Option<String>,
    pub(crate) features: FeatureOptions,
    pub(crate) variant: Option<String>,
}

struct LoadedCrate {
    target: CrateTarget,
    krate: Arc<Crate>,
}

/// The targets and sections that one `get_item` call renders.
struct RenderRequest {
    raw_targets: Vec<String>,
    parsed_targets: Vec<Result<ItemSelector, DomainError>>,
    sections: Vec<IncludeSection>,
    ctx_lines: usize,
    /// Why a missing registry source archive could not be fetched, added to source misses.
    source_fetch_err: Option<String>,
}

struct RenderedItems {
    crate_name: CrateName,
    version: CrateVersion,
    canonical_paths: Vec<String>,
    markdown: String,
}

impl McpServer {
    /// Executes `search_items` returning a typed [`ToolError`].
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] if input validation, version resolution, fetching,
    /// caching, parsing, or search fails.
    pub async fn run_search(&self, params: SearchItemsParams) -> Result<String, ToolError> {
        self.run_search_structured(params)
            .await
            .map(|(text, _)| text)
    }

    async fn run_search_structured(
        &self,
        params: SearchItemsParams,
    ) -> Result<(String, search::SearchOutput), ToolError> {
        let loaded = self
            .load_crate(
                &params.crate_name,
                params.version.as_deref(),
                params.source,
                params.member.as_deref(),
                FeatureFlags {
                    features: params.features,
                    no_default_features: params.no_default_features,
                    all_features: params.all_features,
                },
            )
            .await?;
        let index = self
            .search
            .get_or_build_async(Arc::clone(&loaded.krate), loaded.target.name.clone())
            .await?;
        let results = index.search(&SearchQuery {
            query: params.query.as_deref(),
            mode: params.mode.unwrap_or_default(),
            kind: params.kind,
            path_filter: params.path.as_deref(),
            limit: params.limit.unwrap_or(DEFAULT_SEARCH_LIMIT),
        })?;
        let text = search::format_results(
            &loaded.target.name,
            &loaded.target.version,
            params.query.as_deref(),
            &results,
        );
        let data = search::SearchOutput::from_results(
            &loaded.target.name,
            &loaded.target.version,
            params.query.as_deref(),
            &results,
        );
        Ok((text, data))
    }

    /// Executes `get_item` returning a typed [`ToolError`].
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] if input validation, version resolution, fetching,
    /// caching, parsing, or item lookup fails.
    pub async fn lookup_item(&self, params: GetItemParams) -> Result<String, ToolError> {
        self.resolve_and_render_items(params)
            .await
            .map(|rendered| rendered.markdown)
    }

    pub(crate) fn cache(&self) -> &DocsCache {
        &self.cache
    }

    pub(crate) async fn resolve_version(
        &self,
        crate_name: &CrateName,
        version: &VersionSpec,
    ) -> Result<CrateVersion, ToolError> {
        self.cache
            .resolve_version(crate_name, version, || async {
                self.source
                    .resolve_version(crate_name, version)
                    .await
                    .map_err(ToolError::from)
            })
            .await
    }

    async fn resolve_and_render_items(
        &self,
        params: GetItemParams,
    ) -> Result<RenderedItems, ToolError> {
        let raw_targets = match (params.path, params.items) {
            (Some(single), None) => vec![single],
            (None, Some(batch)) if batch.len() > MAX_BATCH_ITEMS => {
                return Err(QueryError::InvalidTarget {
                    reason: "batch `items` exceeds maximum of 25 items per call",
                }
                .into());
            }
            (None, Some(batch)) if !batch.is_empty() => batch,
            (Some(_), Some(_)) => {
                return Err(QueryError::InvalidTarget {
                    reason: "specify either `path` or `items`, not both",
                }
                .into());
            }
            (None, None | Some(_)) => {
                return Err(QueryError::InvalidTarget {
                    reason: "specify `path` or a non-empty `items` list",
                }
                .into());
            }
        };
        let is_batch = raw_targets.len() > 1;
        let mut parsed_targets: Vec<Result<ItemSelector, DomainError>> = raw_targets
            .iter()
            .map(|raw| raw.parse::<ItemSelector>())
            .collect();
        if !is_batch && parsed_targets[0].is_err() {
            return Err(parsed_targets.remove(0).unwrap_err().into());
        }
        let needs_id_paths = parsed_targets
            .iter()
            .any(|res| matches!(res, Ok(ItemSelector::Id(_))));

        let loaded = self
            .load_crate(
                &params.crate_name,
                params.version.as_deref(),
                params.source,
                params.member.as_deref(),
                FeatureFlags {
                    features: params.features,
                    no_default_features: params.no_default_features,
                    all_features: params.all_features,
                },
            )
            .await?;

        let search_index = if needs_id_paths {
            Some(
                self.search
                    .get_or_build_async(Arc::clone(&loaded.krate), loaded.target.name.clone())
                    .await?,
            )
        } else {
            None
        };

        let sections = params
            .include
            .unwrap_or_else(|| IncludeSection::default_set().to_vec());
        let ctx_lines = params
            .context_lines
            .unwrap_or(DEFAULT_CONTEXT_LINES)
            .min(MAX_CONTEXT_LINES);
        let source_fetch_err = if sections.contains(&IncludeSection::Source)
            && let CacheSlot::Registry { name, version } = &loaded.target.slot
            && let Err(err) =
                sources::fetch_registry_source_if_missing(&self.cache, &self.source, name, version)
                    .await
        {
            Some(format!(
                "failed to fetch source archive ({err}); run `cache_crate` when online or build locally with Cargo"
            ))
        } else {
            None
        };
        let cache = Arc::clone(&self.cache);
        let request = RenderRequest {
            raw_targets,
            parsed_targets,
            sections,
            ctx_lines,
            source_fetch_err,
        };
        tokio::task::spawn_blocking(move || {
            render_targets_blocking(loaded, search_index.as_deref(), &cache, request)
        })
        .await?
    }

    async fn load_crate(
        &self,
        raw_crate: &str,
        raw_version: Option<&str>,
        source: Option<SourceParam>,
        member: Option<&str>,
        flags: FeatureFlags,
    ) -> Result<LoadedCrate, ToolError> {
        let target = resolve_target(
            &self.cache,
            &self.source,
            raw_crate,
            raw_version,
            source,
            member,
            flags,
        )
        .await?;
        let krate = load_target(&self.cache, &self.source, &target).await?;
        Ok(LoadedCrate { target, krate })
    }
}

pub(crate) async fn resolve_target(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    raw_crate: &str,
    raw_version: Option<&str>,
    source: Option<SourceParam>,
    member: Option<&str>,
    flags: FeatureFlags,
) -> Result<CrateTarget, ToolError> {
    let name: CrateName = raw_crate.parse()?;
    if let Some(m) = member {
        crate::cache::validate_member_name(m)?;
    }
    let features = FeatureOptions::new(
        flags.features,
        flags.no_default_features,
        flags.all_features,
    )?;
    let variant = features.variant_key()?;
    let explicit = source.map(cache_tools::parse_source_param).transpose()?;
    let (reg_name, spec) = match explicit {
        Some(
            ref src @ (Source::Git {
                url: _,
                reference: _,
                name: _,
            }
            | Source::Path { path: _, name: _ }),
        ) => {
            let (slot, resolved_member, version) =
                sources::resolve_cached_source(cache, src, &name, member, variant.as_deref())?;
            return Ok(CrateTarget {
                name,
                version,
                slot,
                member: resolved_member,
                features,
                variant,
            });
        }
        Some(Source::Registry { name, version }) => (name, version),
        None => {
            let spec: VersionSpec = raw_version.map_or(Ok(VersionSpec::Latest), str::parse)?;
            (name, spec)
        }
    };
    let version = resolve_read_version(
        cache,
        docs_rs,
        &reg_name,
        &spec,
        variant.as_deref(),
        &features,
    )
    .await?;
    let slot = CacheSlot::registry(reg_name.clone(), version.clone());
    Ok(CrateTarget {
        name: reg_name,
        version,
        slot,
        member: None,
        features,
        variant,
    })
}

/// Resolves the registry version that a read tool loads, preferring cached docs.
async fn resolve_read_version(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    name: &CrateName,
    spec: &VersionSpec,
    variant: Option<&str>,
    features: &FeatureOptions,
) -> Result<CrateVersion, ToolError> {
    if let Some(key) = variant {
        // Read tools never build a feature variant, so a crates.io version could not load,
        // and caching one would hide the version that `cache_crate` builds.
        return cache
            .resolve_version_for(name, spec, CachedDocs::Variant(key.to_owned()), || async {
                Err(variant_not_cached(name, features))
            })
            .await;
    }
    // A cached version whose variants need a choice beats crates.io, so the ambiguity error
    // appears offline. It stays out of the resolution TTL, which keeps readable answers only.
    if cache
        .find_cached_version(name, spec, CachedDocs::Readable)
        .await?
        .is_none()
        && let Some(version) = cache
            .find_cached_version(name, spec, CachedDocs::Any)
            .await?
    {
        return Ok(version);
    }
    cache
        .resolve_version_for(name, spec, CachedDocs::Readable, || async {
            docs_rs
                .resolve_version(name, spec)
                .await
                .map_err(ToolError::from)
        })
        .await
}

pub(crate) async fn load_target(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    target: &CrateTarget,
) -> Result<Arc<Crate>, ToolError> {
    let effective_variant = resolve_effective_variant(cache, target).await?;
    if let Some(vk) = effective_variant {
        return cache
            .get_cached_slot(&target.slot, target.member.as_deref(), Some(&vk))
            .await
            .ok_or_else(|| variant_not_cached(&target.name, &target.features));
    }
    match &target.slot {
        CacheSlot::Registry { name, version } => {
            cache
                .get_or_load(name, version, || async {
                    docs_rs
                        .fetch_rustdoc_json(name, version)
                        .await
                        .map_err(ToolError::from)
                })
                .await
        }
        CacheSlot::Git {
            url_hash: _,
            commit: _,
        }
        | CacheSlot::Path { path_hash: _ } => cache
            .get_cached_slot(&target.slot, target.member.as_deref(), None)
            .await
            .ok_or_else(|| {
                SourceLoadError::Invalid(format!(
                    "cached docs not found for `{}` in requested source; call `cache_crate` first",
                    target.name
                ))
                .into()
            }),
    }
}

fn variant_not_cached(name: &CrateName, features: &FeatureOptions) -> ToolError {
    SourceLoadError::Invalid(format!(
        "cached docs not found for `{name}` ({features}); call `cache_crate` with the same features first"
    ))
    .into()
}

async fn resolve_effective_variant(
    cache: &DocsCache,
    target: &CrateTarget,
) -> Result<Option<String>, ToolError> {
    if target.variant.is_some() {
        return Ok(target.variant.clone());
    }
    let mut base_dir = cache.slot_dir(&target.slot);
    if let Some(m) = target.member.as_deref() {
        base_dir = base_dir.join("members").join(m);
    }
    let crate_name = target.name.clone();
    tokio::task::spawn_blocking(move || match ReadableDocs::in_dir(&base_dir) {
        ReadableDocs::Automatic | ReadableDocs::Missing => Ok(None),
        ReadableDocs::Variant(key) => Ok(Some(key)),
        ReadableDocs::Ambiguous(keys) => {
            let labels: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let meta_path = base_dir.join("variants").join(&k).join("variant.json");
                    read_json::<VariantMetadata>(&meta_path)
                        .map_or(k, |vm| vm.requested.to_string())
                })
                .collect();
            Err(SourceLoadError::Invalid(format!(
                "multiple feature variants are cached for `{crate_name}` ({}); pass `features`, `no_default_features`, or `all_features` to select one",
                labels.join(", ")
            ))
            .into())
        }
    })
    .await?
}

fn render_targets_blocking(
    loaded: LoadedCrate,
    search_index: Option<&search::SearchIndex>,
    cache: &DocsCache,
    request: RenderRequest,
) -> Result<RenderedItems, ToolError> {
    let RenderRequest {
        raw_targets,
        parsed_targets,
        sections,
        ctx_lines,
        source_fetch_err,
    } = request;
    let sections = sections.as_slice();
    let source_fetch_err = source_fetch_err.as_deref();
    let want_source = sections.contains(&IncludeSection::Source);
    let source_only = want_source && sections.iter().all(|s| *s == IncludeSection::Source);
    let mut reader = want_source.then(|| {
        let roots = source::slot_source_roots(cache, &loaded.target.slot);
        SourceReader::new(
            roots,
            loaded.target.name.clone(),
            loaded.target.version.clone(),
        )
    });
    let id_paths = search_index.map(search::SearchIndex::id_paths);

    let is_batch = raw_targets.len() > 1;
    let mut blocks = Vec::with_capacity(raw_targets.len());
    let mut canonical_paths = Vec::with_capacity(raw_targets.len());
    let mut first_err: Option<ToolError> = None;
    let mut any_ok = false;

    for (raw, parsed) in raw_targets.into_iter().zip(parsed_targets) {
        let (label, res): (String, Result<Vec<(String, String)>, ToolError>) = match parsed {
            Err(err) => (raw, Err(err.into())),
            Ok(selector) => {
                let label = selector.to_string();
                let rendered = query::resolve_selector_all(
                    &loaded.krate,
                    &loaded.target.name,
                    &loaded.target.version,
                    &selector,
                    id_paths,
                )
                .map_err(ToolError::from)
                .and_then(|resolved_items| {
                    let mut out = Vec::with_capacity(resolved_items.len());
                    for resolved in resolved_items {
                        let mut md = query::render_item(
                            &loaded.krate,
                            &loaded.target.name,
                            &loaded.target.version,
                            &resolved,
                            sections,
                        );
                        if let Some(source_reader) = reader.as_mut() {
                            let res = source_reader
                                .read_span(resolved.item.span.as_ref(), ctx_lines)
                                .map_err(|err| match (err, source_fetch_err) {
                                    (SourceReadError::Unavailable { reason }, Some(hint)) => {
                                        SourceReadError::Unavailable {
                                            reason: format!("{reason}; {hint}"),
                                        }
                                    }
                                    (err, _) => err,
                                });
                            match res {
                                Ok(src) => md.push_str(&format!("\n\n{src}")),
                                Err(err) if source_only => return Err(err.into()),
                                Err(err) => md.push_str(&format!(
                                    "\n\n## Source\n\n*Source unavailable: {err}*"
                                )),
                            }
                        }
                        out.push((resolved.path, md));
                    }
                    Ok(out)
                });
                (label, rendered)
            }
        };
        match res {
            Ok(items) => {
                any_ok = true;
                for (path, md) in items {
                    if !canonical_paths.contains(&path) {
                        canonical_paths.push(path);
                    }
                    blocks.push(md);
                }
            }
            Err(err) if !is_batch => return Err(err),
            Err(err) => {
                blocks.push(format!("# {label}\n\n*Error: {err}*"));
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }
    if !any_ok && let Some(err) = first_err {
        return Err(err);
    }
    Ok(RenderedItems {
        crate_name: loaded.target.name,
        version: loaded.target.version,
        canonical_paths,
        markdown: blocks.join("\n\n---\n\n"),
    })
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        let implementation = Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
            .with_title("Rust Docs MCP");
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_completions()
                .enable_tasks()
                .build(),
        )
        .with_server_info(implementation)
        .with_instructions(surface::SERVER_INSTRUCTIONS)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let protocol_version = context.protocol_version();
        let tcc = ToolCallContext::new(self, request, context);
        let response = self.tool_router.call(tcc).await?;
        Ok(surface::adapt_call_tool_response(
            response,
            protocol_version.as_ref(),
        ))
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        surface::list_resources(request.as_ref())
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        surface::list_resource_templates(request.as_ref())
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        surface::read_resource(self, request.uri)
            .await
            .map(Into::into)
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        surface::complete(&self.cache, request).await
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, ErrorData> {
        self.tasks
            .get_task(&request.task_id)
            .map(GetTaskResult::new)
    }

    async fn update_task(
        &self,
        request: UpdateTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        self.tasks
            .update_task(&request.task_id, request.input_responses)
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        self.tasks.cancel_task(&request.task_id)
    }
}

/// Runs the MCP server over standard input and standard output until EOF.
///
/// # Errors
///
/// Returns [`McpError`] if transport startup or the server task fails.
pub async fn serve_stdio(server: McpServer) -> Result<(), McpError> {
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(Box::new)?;
    let _quit_reason = running.waiting().await?;
    Ok(())
}
