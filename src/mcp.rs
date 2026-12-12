//! MCP stdio server built on `rmcp 3.13`.

use crate::cache::{CacheError, CacheSlot, CachedDocs, Docs, DocsCache, ReadableDocs};
use crate::cache_tools::{
    self, CacheCrateParams, CacheStatusParams, RemoveCrateParams, SourceParam,
};
use crate::docs_rs::{DepLookup, DocsRsClient, HopMode, HopWalk, ResolvedCrate, SourceError};
use crate::domain::{CrateName, CrateVersion, DomainError, VersionSpec};
use crate::query::{self, IncludeSection, ItemSelector, QueryError, ReexportHop, ResolvedItem};
use crate::rustdoc::ItemId;
use crate::search::{self, DEFAULT_SEARCH_LIMIT, SearchError, SearchItemsParams, SearchQuery};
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
    ReadResourceRequestParams, ReadResourceResponse, Resource, ServerCapabilities, ServerConfig,
    UpdateTaskParams,
};
use rmcp::service::{RequestContext, RoleServer, ServerInitializeError};
use rmcp::task_manager::TaskManager;
use rmcp::{ServerHandler, ServiceExt as _, schemars, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;

/// Maximum number of item targets accepted in a single batch `get_item` call.
pub const MAX_BATCH_ITEMS: usize = 25;
/// Maximum cross-crate re-export hops followed from one starting path.
const MAX_REEXPORT_HOPS: usize = 3;
/// Maximum external dependency crate loads attempted for one target path.
const MAX_REEXPORT_ATTEMPTS: usize = 8;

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

impl ToolError {
    fn source_error(&self) -> Option<&SourceError> {
        match self {
            Self::Source(e) => Some(e),
            Self::Domain(_) | Self::Cache(_) | Self::Query(_) | Self::Search(_) => None,
            Self::SourceRead(_) | Self::SourceLoad(_) | Self::TaskJoin(_) => None,
        }
    }
}

/// Wire parameters for the `get_item` tool (shared by MCP and CLI `call`).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub struct GetItemParams {
    /// Crate name (for example `"serde"`).
    #[serde(rename = "crate")]
    pub crate_name: String,
    /// Exact version (`"1.0.219"`), semver requirement (`"^1.0"`), or `"latest"` (default: `"latest"`). `"latest"` and requirements check crates.io at most once a day per crate and move to a newer matching release when docs.rs serves it, falling back to the newest cached match if crates.io or docs.rs is unavailable; call `cache_crate` with `force: true` to check now.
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
    #[serde(default, deserialize_with = "cache_tools::deserialize_source")]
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
            source,
            tasks: TaskManager::new(),
            tool_router,
        }
    }

    /// Look up one or more Rust items by path or item ID and return compact Markdown with signature, docs, methods, and optional source. A path returns every item sharing that path (for example a module and a macro or function); pass an item ID for a single item.
    #[tool]
    pub async fn get_item(
        &self,
        Parameters(params): Parameters<GetItemParams>,
    ) -> Result<CallToolResult, String> {
        let rendered = self
            .resolve_and_render_items(params)
            .await
            .map_err(|err| err.to_string())?;
        Ok(surface::markdown_result(rendered.markdown, rendered.links))
    }

    /// Get a compact crate overview with its module tree (`structure`), `features`, direct `deps`, and local dependency `tree`.
    #[tool]
    pub async fn crate_overview(
        &self,
        Parameters(params): Parameters<crate::overview::CrateOverviewParams>,
    ) -> Result<surface::StructuredResult<crate::overview::CrateOverviewOutput>, String> {
        let (text, data) =
            crate::overview::crate_overview(&self.cache, &self.source, params).await?;
        Ok(surface::StructuredResult::new(text, data))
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
        Ok(surface::StructuredResult::new(text, data))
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
        Ok(surface::StructuredResult::new(data.to_compact_text(), data))
    }
}

/// Whether a read checks crates.io once a day for newer releases or stays cache-first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum FreshnessPolicy {
    #[default]
    DailyCheck,
    CacheFirst,
}

/// Raw caller feature flags shared by `get_item`, `search_items`, and `crate_overview`.
#[derive(Debug, Default)]
pub(crate) struct FeatureFlags {
    pub(crate) features: Option<Vec<String>>,
    pub(crate) no_default_features: Option<bool>,
    pub(crate) all_features: Option<bool>,
    pub(crate) freshness: FreshnessPolicy,
}

/// Validated crate target resolved to a concrete version and cache slot.
#[derive(Clone)]
pub(crate) struct CrateTarget {
    pub(crate) name: CrateName,
    pub(crate) version: CrateVersion,
    pub(crate) slot: CacheSlot,
    pub(crate) member: Option<String>,
    pub(crate) features: FeatureOptions,
    pub(crate) variant: Option<String>,
}

#[derive(Clone)]
struct LoadedCrate {
    target: CrateTarget,
    krate: Arc<Docs>,
}

struct ResolvedTarget {
    loaded: LoadedCrate,
    item_id: ItemId,
    path: String,
    reexported_as: Option<String>,
    ext_hop: Option<ReexportHop>,
}

struct PendingTarget {
    label: String,
    result: Result<Vec<ResolvedTarget>, ToolError>,
}

struct RenderedItems {
    links: Vec<Resource>,
    markdown: String,
}

impl McpServer {
    async fn run_search_structured(
        &self,
        params: SearchItemsParams,
    ) -> Result<(String, search::SearchOutput), ToolError> {
        let flags = FeatureFlags {
            features: params.features,
            no_default_features: params.no_default_features,
            all_features: params.all_features,
            freshness: FreshnessPolicy::DailyCheck,
        };
        let c = &params.crate_name;
        let (v, m) = (params.version.as_deref(), params.member.as_deref());
        let loaded = self.load_crate(c, v, params.source, m, flags).await?;
        tokio::task::spawn_blocking(move || {
            let index = loaded.krate.search_index(&loaded.target.name);
            let results = index.search(&SearchQuery {
                query: params.query.as_deref(),
                mode: params.mode.unwrap_or_default(),
                kind: params.kind,
                path_filter: params.path.as_deref(),
                limit: params.limit.unwrap_or(DEFAULT_SEARCH_LIMIT),
            })?;
            let (t, q) = (&loaded.target, params.query.as_deref());
            let text = search::format_results(&t.name, &t.version, q, &results);
            let data = search::SearchOutput::from_results(&t.name, &t.version, q, &results);
            Ok((text, data))
        })
        .await?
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
            .map(|r| r.markdown)
    }

    pub(crate) fn cache(&self) -> &DocsCache {
        &self.cache
    }

    pub(crate) async fn resolve_crate(
        &self,
        crate_name: &CrateName,
        version: &VersionSpec,
    ) -> Result<ResolvedCrate, ToolError> {
        self.cache
            .resolve_crate(crate_name, version, || async {
                self.source
                    .resolve_crate(crate_name, version)
                    .await
                    .map_err(ToolError::from)
            })
            .await
    }

    async fn resolve_and_render_items(
        &self,
        params: GetItemParams,
    ) -> Result<RenderedItems, ToolError> {
        let bad = |reason| Err(ToolError::from(QueryError::InvalidTarget { reason }));
        let raw_targets = match (params.path, params.items) {
            (Some(single), None) => vec![single],
            (None, Some(b)) if b.len() > MAX_BATCH_ITEMS => {
                return bad("batch `items` exceeds maximum of 25 items per call");
            }
            (None, Some(batch)) if !batch.is_empty() => batch,
            (Some(_), Some(_)) => return bad("specify either `path` or `items`, not both"),
            (None, None | Some(_)) => return bad("specify `path` or a non-empty `items` list"),
        };
        let mut parsed: Vec<_> = raw_targets
            .iter()
            .map(|r| r.parse::<ItemSelector>())
            .collect();
        if raw_targets.len() == 1 && parsed[0].is_err() {
            return Err(parsed.remove(0).unwrap_err().into());
        }

        let flags = FeatureFlags {
            features: params.features,
            no_default_features: params.no_default_features,
            all_features: params.all_features,
            freshness: FreshnessPolicy::DailyCheck,
        };
        let c = &params.crate_name;
        let (v, m) = (params.version.as_deref(), params.member.as_deref());
        let loaded = self.load_crate(c, v, params.source, m, flags).await?;

        let sec = params
            .include
            .unwrap_or_else(|| IncludeSection::default_set().to_vec());
        let ctx = params.context_lines.unwrap_or(DEFAULT_CONTEXT_LINES);
        let ctx = ctx.min(MAX_CONTEXT_LINES);
        let mut source_errs: HashMap<CacheSlot, Option<String>> = HashMap::new();
        let mut pending = Vec::with_capacity(raw_targets.len());
        let want_source = sec.contains(&IncludeSection::Source);
        let (remaining, mode) = (MAX_REEXPORT_ATTEMPTS, HopMode::Online);
        let mut walk = HopWalk { remaining, mode };
        for (raw, parsed) in raw_targets.into_iter().zip(parsed) {
            let label = parsed.as_ref().map_or(raw, ToString::to_string);
            let result = match parsed {
                Ok(sel) => {
                    walk.remaining = MAX_REEXPORT_ATTEMPTS;
                    self.resolve_at_depth(loaded.clone(), sel, None, 0, &mut walk)
                        .await
                }
                Err(err) => Err(err.into()),
            };
            if want_source && let Ok(items) = &result {
                let (c, s) = (&self.cache, &self.source);
                for item in items {
                    let slot = &item.loaded.target.slot;
                    if let CacheSlot::Registry { name, version } = slot
                        && !source_errs.contains_key(slot)
                    {
                        let r = sources::fetch_registry_source_if_missing(c, s, name, version);
                        let err = r.await.err().map(|e| format!("failed to fetch source archive ({e}); run `cache_crate` when online or build locally with Cargo"));
                        source_errs.insert(slot.clone(), err);
                    }
                }
            }
            pending.push(PendingTarget { label, result });
        }
        let cache = Arc::clone(&self.cache);
        tokio::task::spawn_blocking(move || {
            render_pending(&cache, pending, &sec, ctx, &source_errs)
        })
        .await?
    }

    async fn resolve_at_depth(
        &self,
        loaded: LoadedCrate,
        selector: ItemSelector,
        reexported_as: Option<String>,
        depth: usize,
        walk: &mut HopWalk,
    ) -> Result<Vec<ResolvedTarget>, ToolError> {
        let is_path = matches!(selector, ItemSelector::Path(_));
        let can_hop = is_path && loaded.target.slot.is_registry();
        let (name, version) = (loaded.target.name.clone(), loaded.target.version.clone());
        let parent = ResolvedCrate { name, version };
        let via = reexported_as.clone().unwrap_or_else(|| match &selector {
            ItemSelector::Path(p) => {
                query::normalize_path(&loaded.krate, &parent.name, p).join("::")
            }
            ItemSelector::Id(_) => String::new(),
        });
        let res = tokio::task::spawn_blocking(move || {
            let (t, k) = (&loaded.target, &loaded.krate);
            let id_paths = (!is_path).then(|| k.search_index(&t.name).id_paths());
            let found = query::resolve_selector_all(k, &t.name, &t.version, &selector, id_paths)?;
            let hop = |i| {
                is_path
                    .then(|| query::external_use_hop(k, i, &[]))
                    .flatten()
            };
            Ok::<_, QueryError>(
                found
                    .into_iter()
                    .map(|r| ResolvedTarget {
                        ext_hop: hop(r.item),
                        loaded: loaded.clone(),
                        item_id: r.item.id,
                        path: r.path,
                        reexported_as: reexported_as.clone(),
                    })
                    .collect(),
            )
        })
        .await?;
        match res {
            Ok(items) if !can_hop => Ok(items),
            Ok(items) if depth > 0 && items.iter().all(|r| r.ext_hop.is_some()) => {
                let hops = items.into_iter().filter_map(|r| r.ext_hop).collect();
                let reason = "re-export hop unresolved";
                let err = QueryError::InvalidTarget { reason };
                self.try_hops(&parent, hops, &via, depth + 1, walk, None)
                    .await
                    .ok_or_else(|| err.into())
            }
            Ok(items) => {
                let mut out: Vec<ResolvedTarget> = Vec::with_capacity(items.len());
                for mut item in items {
                    let found = if let Some(h) = item.ext_hop.take() {
                        self.try_hops(&parent, vec![h], &via, depth + 1, walk, None)
                            .await
                    } else {
                        None
                    };
                    for r in found.unwrap_or_else(|| vec![item]) {
                        if !out.iter().any(|e| {
                            e.item_id == r.item_id && e.loaded.target.slot == r.loaded.target.slot
                        }) {
                            out.push(r);
                        }
                    }
                }
                Ok(out)
            }
            Err(mut err) if can_hop => {
                match &mut err {
                    QueryError::ItemNotFound {
                        reexports,
                        crate_name: _,
                        version: _,
                        selector: _,
                    } => {
                        let hops = reexports.hops().to_vec();
                        if let Some(hit) = self
                            .try_hops(&parent, hops, &via, depth + 1, walk, Some(reexports))
                            .await
                        {
                            return Ok(hit);
                        }
                    }
                    QueryError::InvalidTarget { reason: _ } => {}
                }
                Err(err.into())
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn try_hops(
        &self,
        parent: &ResolvedCrate,
        hops: Vec<ReexportHop>,
        via: &str,
        next_depth: usize,
        walk: &mut HopWalk,
        mut miss: Option<&mut query::Reexports>,
    ) -> Option<Vec<ResolvedTarget>> {
        if next_depth > MAX_REEXPORT_HOPS {
            return None;
        }
        let (s, c) = (&self.source, &self.cache);
        for hop in hops {
            let Some(target) = hop.target.segments().first() else {
                continue;
            };
            let dep = match s.resolve_dep(c, parent, target, walk).await {
                DepLookup::Resolved(dep) => dep,
                DepLookup::NotADependency | DepLookup::FailedRecently => continue,
                DepLookup::AttemptsExhausted => break,
                DepLookup::TransportFailed => {
                    walk.mode = HopMode::CacheOnly;
                    break;
                }
            };
            if walk.remaining == 0 {
                break;
            }
            walk.remaining -= 1;
            let (pkg, ver) = (dep.package.as_str(), dep.req.to_string());
            let flags = FeatureFlags {
                features: None,
                no_default_features: None,
                all_features: None,
                freshness: FreshnessPolicy::CacheFirst,
            };
            let dep_loaded = match self.load_crate(pkg, Some(&ver), None, None, flags).await {
                Ok(loaded) => loaded,
                Err(err) => {
                    tracing::debug!("re-export load {pkg} {ver} failed: {err}");
                    match s.record_failure(c, dep, err.source_error()).await {
                        HopMode::Online => {}
                        HopMode::CacheOnly => walk.mode = HopMode::CacheOnly,
                    }
                    continue;
                }
            };
            let sel = ItemSelector::Path(hop.target.clone());
            let ask = Some(via.to_owned());
            let fut = self.resolve_at_depth(dep_loaded, sel, ask, next_depth, walk);
            match Box::pin(fut).await {
                Ok(found) => return Some(found),
                Err(err) => {
                    if let Some(dst) = miss.as_deref_mut()
                        && let ToolError::Query(query_err) = &err
                    {
                        match query_err {
                            QueryError::ItemNotFound {
                                reexports,
                                crate_name: _,
                                version: _,
                                selector: _,
                            } => dst.merge_from_hop(&hop, via, reexports),
                            QueryError::InvalidTarget { reason: _ } => {}
                        }
                    }
                    tracing::debug!("re-export hop via `{via}` missed: {err}");
                }
            }
        }
        None
    }

    async fn load_crate(
        &self,
        raw_crate: &str,
        raw_version: Option<&str>,
        source: Option<SourceParam>,
        member: Option<&str>,
        flags: FeatureFlags,
    ) -> Result<LoadedCrate, ToolError> {
        let (c, s) = (&self.cache, &self.source);
        let target = resolve_target(c, s, raw_crate, raw_version, source, member, flags).await?;
        let krate = load_target(c, s, &target).await?;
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
                sources::resolve_cached_source(cache, src, &name, member, variant.as_deref())
                    .await?;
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
    let resolved = resolve_read_crate(
        cache,
        docs_rs,
        &reg_name,
        &spec,
        variant.as_deref(),
        &features,
        flags.freshness,
    )
    .await?;
    let slot = CacheSlot::registry(resolved.name.clone(), resolved.version.clone());
    Ok(CrateTarget {
        name: resolved.name,
        version: resolved.version,
        slot,
        member: None,
        features,
        variant,
    })
}

/// Resolves the canonical registry crate name and version that a read tool loads, preferring
/// cached docs.
async fn resolve_read_crate(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    name: &CrateName,
    spec: &VersionSpec,
    variant: Option<&str>,
    features: &FeatureOptions,
    freshness: FreshnessPolicy,
) -> Result<ResolvedCrate, ToolError> {
    if let Some(key) = variant {
        // Read tools never build a feature variant, so a crates.io version could not load.
        return cache
            .find_cached_crate(name, spec, CachedDocs::Variant(key.to_owned()))
            .await?
            .ok_or_else(|| variant_not_cached(name, features));
    }
    // Disk answers are read fresh, so docs that `cache_crate` adds count at once. A cached
    // version whose variants need a choice still beats crates.io, so the ambiguity error
    // appears offline. Only crates.io answers enter the resolution TTL.
    for docs in [CachedDocs::Readable, CachedDocs::Any] {
        if let Some(cached) = cache.find_cached_crate(name, spec, docs.clone()).await? {
            if matches!(docs, CachedDocs::Readable)
                && freshness == FreshnessPolicy::DailyCheck
                && matches!(spec, VersionSpec::Latest | VersionSpec::Req(_))
                && let Some(target) = docs_rs.newer_than_cached(cache, &cached, spec).await
            {
                let opt = docs_rs.optional();
                let res = cache
                    .get_or_load(&cached.name, &target.version, || async {
                        opt.fetch_rustdoc_json(&target.name, &target.version)
                            .await
                            .map_err(ToolError::from)
                    })
                    .await;
                match res {
                    Ok(_) => {
                        let (name, version) = (cached.name, target.version);
                        return Ok(ResolvedCrate { name, version });
                    }
                    Err(err) => {
                        tracing::debug!("upgrade {} {} failed: {err}", cached.name, target.version);
                        let slot = CacheSlot::registry(cached.name.clone(), target.version);
                        let src = err.source_error();
                        docs_rs.note_upgrade_failure(cache, &slot, src).await;
                    }
                }
            }
            return Ok(cached);
        }
    }
    cache
        .resolve_crate_for(name, spec, CachedDocs::Readable, || async {
            docs_rs
                .resolve_crate_daily(cache, name, spec)
                .await
                .map_err(ToolError::from)
        })
        .await
}

pub(crate) async fn load_target(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    target: &CrateTarget,
) -> Result<Arc<Docs>, ToolError> {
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

fn render_pending(
    cache: &DocsCache,
    pending: Vec<PendingTarget>,
    sections: &[IncludeSection],
    ctx_lines: usize,
    errs: &HashMap<CacheSlot, Option<String>>,
) -> Result<RenderedItems, ToolError> {
    let is_batch = pending.len() > 1;
    let want_src = sections.contains(&IncludeSection::Source);
    let src_only = want_src && sections.iter().all(|s| *s == IncludeSection::Source);
    let mut readers: HashMap<CacheSlot, SourceReader> = HashMap::new();
    let mut blocks = Vec::with_capacity(pending.len());
    let mut links: Vec<Resource> = Vec::with_capacity(pending.len());
    let (mut first_err, mut any_ok) = (None, false);
    for target in pending {
        let (prev_blocks, prev_links) = (blocks.len(), links.len());
        let target_res = target.result.and_then(|items| {
            for r in items {
                let (t, k) = (&r.loaded.target, &r.loaded.krate);
                let Some(item) = k.index.get(&r.item_id) else {
                    continue;
                };
                let via = r.reexported_as.as_deref();
                let res = ResolvedItem { item, path: r.path };
                let mut md = query::render_item_as(k, &t.name, &t.version, &res, sections, via);
                if want_src {
                    let reader = readers.entry(t.slot.clone()).or_insert_with(|| {
                        let roots = source::slot_source_roots(cache, &t.slot);
                        SourceReader::new(roots, t.name.clone(), t.version.clone())
                    });
                    match reader.read_span(item.span.as_ref(), ctx_lines) {
                        Ok(src) => md.push_str(&format!("\n\n{src}")),
                        Err(mut err) => {
                            if let Some(h) = errs.get(&t.slot).and_then(Option::as_deref)
                                && let SourceReadError::Unavailable { reason } = &mut err
                            {
                                reason.push_str(&format!("; {h}"));
                            }
                            if src_only {
                                return Err(err.into());
                            }
                            md.push_str(&format!("\n\n## Source\n\n*Source unavailable: {err}*"));
                        }
                    }
                }
                let link = surface::item_resource_link(&t.name, &t.version, &res.path);
                if !links.iter().any(|l| l.uri == link.uri) {
                    links.push(link);
                }
                blocks.push(md);
            }
            Ok(())
        });
        match target_res {
            Ok(()) => any_ok = true,
            Err(err) => {
                blocks.truncate(prev_blocks);
                links.truncate(prev_links);
                if !is_batch {
                    return Err(err);
                }
                blocks.push(format!("# {}\n\n*Error: {err}*", target.label));
                first_err.get_or_insert(err);
            }
        }
    }
    if !any_ok && let Some(err) = first_err {
        return Err(err);
    }
    let markdown = blocks.join("\n\n---\n\n");
    Ok(RenderedItems { links, markdown })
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
