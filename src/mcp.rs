//! MCP stdio server built on `rmcp 3.13`.

use crate::cache::{CacheError, CacheSlot, CachedDocs, Docs, DocsCache, ReadableDocs};
use crate::cache_tools::{
    self, CacheCrateParams, CacheStatusParams, RemoveCrateParams, SourceParam,
};
use crate::docs_rs::{DocsRsClient, ResolvedCrate, SourceError};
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
use std::collections::{HashMap, HashSet};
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

/// Wire parameters for the `get_item` tool (shared by MCP and CLI `call`).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct GetItemParams {
    /// Crate name (for example `"serde"`).
    #[serde(rename = "crate")]
    pub crate_name: String,
    /// Exact version (`"1.0.219"`), semver requirement (`"^1.0"`), or `"latest"` (default: `"latest"`). `"latest"` and requirements read the newest matching version in the cache and ask crates.io only when none is cached; call `cache_crate` with `force: true` to move to the newest release.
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

/// Raw caller feature flags shared by `get_item`, `search_items`, and `crate_overview`.
#[derive(Debug, Default)]
pub(crate) struct FeatureFlags {
    pub(crate) features: Option<Vec<String>>,
    pub(crate) no_default_features: Option<bool>,
    pub(crate) all_features: Option<bool>,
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
        tokio::task::spawn_blocking(move || {
            let index = loaded.krate.search_index(&loaded.target.name);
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
            .map(|rendered| rendered.markdown)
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

        let sections = params
            .include
            .unwrap_or_else(|| IncludeSection::default_set().to_vec());
        let ctx_lines = params
            .context_lines
            .unwrap_or(DEFAULT_CONTEXT_LINES)
            .min(MAX_CONTEXT_LINES);
        let mut source_errs: HashMap<CacheSlot, Option<String>> = HashMap::new();
        let mut pending = Vec::with_capacity(raw_targets.len());
        let want_source = sections.contains(&IncludeSection::Source);
        for (raw, parsed) in raw_targets.into_iter().zip(parsed_targets) {
            let label = parsed.as_ref().map_or(raw, ToString::to_string);
            let result = match parsed {
                Ok(sel) => self.resolve_selector(&loaded, &sel).await,
                Err(err) => Err(err.into()),
            };
            if want_source && let Ok(items) = &result {
                for item in items {
                    let slot = &item.loaded.target.slot;
                    if let CacheSlot::Registry { name, version } = slot
                        && !source_errs.contains_key(slot)
                    {
                        let err = sources::fetch_registry_source_if_missing(
                            &self.cache,
                            &self.source,
                            name,
                            version,
                        )
                        .await
                        .err()
                        .map(|e| format!("failed to fetch source archive ({e}); run `cache_crate` when online or build locally with Cargo"));
                        source_errs.insert(slot.clone(), err);
                    }
                }
            }
            pending.push(PendingTarget { label, result });
        }
        let cache = Arc::clone(&self.cache);
        tokio::task::spawn_blocking(move || {
            render_pending(&cache, pending, &sections, ctx_lines, &source_errs)
        })
        .await?
    }

    async fn resolve_selector(
        &self,
        root: &LoadedCrate,
        selector: &ItemSelector,
    ) -> Result<Vec<ResolvedTarget>, ToolError> {
        let t = &root.target;
        let id_paths = matches!(selector, ItemSelector::Id(_))
            .then(|| root.krate.search_index(&t.name).id_paths());
        let local_res =
            query::resolve_selector_all(&root.krate, &t.name, &t.version, selector, id_paths);
        let path = match selector {
            ItemSelector::Path(path) if t.slot.is_registry() => path,
            ItemSelector::Id(_) | ItemSelector::Path(_) => {
                return Ok(resolved_targets(root, local_res?, None));
            }
        };
        let norm = query::normalize_path(&root.krate, &t.name, path);
        let via = norm.join("::");
        let root_crate = ResolvedCrate {
            name: t.name.clone(),
            version: t.version.clone(),
        };
        let mut attempts = MAX_REEXPORT_ATTEMPTS;
        match local_res {
            Ok(found) => {
                let mut out: Vec<ResolvedTarget> = Vec::with_capacity(found.len());
                for r in found {
                    let next = if let Some(hop) = query::external_use_hop(&root.krate, r.item, &[])
                    {
                        self.follow_hops(&root_crate, vec![hop], &via, &mut attempts)
                            .await
                    } else {
                        None
                    };
                    for item in next.unwrap_or_else(|| resolved_targets(root, vec![r], None)) {
                        if !out.iter().any(|e| {
                            e.item_id == item.item_id
                                && e.loaded.target.slot == item.loaded.target.slot
                        }) {
                            out.push(item);
                        }
                    }
                }
                Ok(out)
            }
            Err(orig_err) => {
                let hops = query::nearest_hops(&root.krate, &norm);
                self.follow_hops(&root_crate, hops, &via, &mut attempts)
                    .await
                    .ok_or_else(|| orig_err.into())
            }
        }
    }

    async fn follow_hops(
        &self,
        root: &ResolvedCrate,
        initial: Vec<ReexportHop>,
        via: &str,
        attempts: &mut usize,
    ) -> Option<Vec<ResolvedTarget>> {
        let mut visited = HashSet::from([(root.clone(), via.to_owned())]);
        let mut stack = Vec::with_capacity(initial.len());
        for hop in initial.into_iter().rev() {
            stack.push(HopFrame {
                parent: root.clone(),
                hop,
                depth: 1,
            });
        }
        while *attempts > 0
            && let Some(frame) = stack.pop()
        {
            let target_crate = &frame.hop.target.segments()[0];
            let Some(dep) = self.source.resolve_dep(&frame.parent, target_crate).await else {
                continue;
            };
            *attempts -= 1;
            let ver = dep.spec.to_string();
            let pkg = dep.package.as_str();
            let flags = FeatureFlags::default();
            let Ok(dep_loaded) = self.load_crate(pkg, Some(&ver), None, None, flags).await else {
                continue;
            };
            let res = ResolvedCrate {
                name: dep_loaded.target.name.clone(),
                version: dep_loaded.target.version.clone(),
            };
            if !visited.insert((res.clone(), frame.hop.target.to_string())) {
                continue;
            }
            let krate = &dep_loaded.krate;
            let path = &frame.hop.target;
            let next_hops = match query::resolve_item_all(krate, &res.name, &res.version, path) {
                Ok(found) => {
                    let ext: Vec<_> = found
                        .iter()
                        .filter_map(|r| query::external_use_hop(krate, r.item, &[]))
                        .collect();
                    if ext.len() < found.len() {
                        return Some(resolved_targets(&dep_loaded, found, Some(via)));
                    }
                    ext
                }
                Err(_) if frame.depth < MAX_REEXPORT_HOPS => {
                    query::nearest_hops(krate, &query::normalize_path(krate, &res.name, path))
                }
                Err(_) => continue,
            };
            if frame.depth < MAX_REEXPORT_HOPS {
                for hop in next_hops.into_iter().rev() {
                    stack.push(HopFrame {
                        parent: res.clone(),
                        hop,
                        depth: frame.depth + 1,
                    });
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
        if let Some(resolved) = cache.find_cached_crate(name, spec, docs).await? {
            return Ok(resolved);
        }
    }
    cache
        .resolve_crate_for(name, spec, CachedDocs::Readable, || async {
            docs_rs
                .resolve_crate(name, spec)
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

fn resolved_targets(
    loaded: &LoadedCrate,
    items: Vec<ResolvedItem<'_>>,
    via: Option<&str>,
) -> Vec<ResolvedTarget> {
    items
        .into_iter()
        .map(|r| ResolvedTarget {
            loaded: loaded.clone(),
            item_id: r.item.id,
            path: r.path,
            reexported_as: via.map(str::to_owned),
        })
        .collect()
}

struct HopFrame {
    parent: ResolvedCrate,
    hop: ReexportHop,
    depth: usize,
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
    let mut blocks = Vec::with_capacity(pending.len());
    let mut links: Vec<Resource> = Vec::with_capacity(pending.len());
    let mut first_err: Option<ToolError> = None;
    let mut any_ok = false;
    for target in pending {
        let items = match target.result {
            Ok(items) => items,
            Err(err) if !is_batch => return Err(err),
            Err(err) => {
                blocks.push(format!("# {}\n\n*Error: {err}*", target.label));
                first_err.get_or_insert(err);
                continue;
            }
        };
        for r in items {
            let t = &r.loaded.target;
            let Some(item) = r.loaded.krate.index.get(&r.item_id) else {
                continue;
            };
            let resolved = ResolvedItem {
                item,
                path: r.path.clone(),
            };
            let via = r.reexported_as.as_deref();
            let mut md = query::render_item_with_reexport(
                &r.loaded.krate,
                &t.name,
                &t.version,
                &resolved,
                sections,
                via,
            );
            if want_src {
                let roots = source::slot_source_roots(cache, &t.slot);
                let mut reader = SourceReader::new(roots, t.name.clone(), t.version.clone());
                match reader.read_span(item.span.as_ref(), ctx_lines) {
                    Ok(src) => md.push_str(&format!("\n\n{src}")),
                    Err(mut err) => {
                        if let (SourceReadError::Unavailable { reason }, Some(h)) =
                            (&mut err, errs.get(&t.slot).and_then(Option::as_deref))
                        {
                            reason.push_str("; ");
                            reason.push_str(h);
                        }
                        if src_only {
                            let err: ToolError = err.into();
                            if !is_batch {
                                return Err(err);
                            }
                            blocks.push(format!("# {}\n\n*Error: {err}*", target.label));
                            first_err.get_or_insert(err);
                            continue;
                        }
                        md.push_str(&format!("\n\n## Source\n\n*Source unavailable: {err}*"));
                    }
                }
            }
            any_ok = true;
            let link = surface::item_resource_link(&t.name, &t.version, &r.path);
            if !links.iter().any(|l| l.uri == link.uri) {
                links.push(link);
            }
            blocks.push(md);
        }
    }
    if !any_ok && let Some(err) = first_err {
        return Err(err);
    }
    Ok(RenderedItems {
        links,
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
