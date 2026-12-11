//! MCP stdio server built on `rmcp 3.13`.

use crate::cache::{CacheError, DEFAULT_LRU_CAPACITY, DocsCache};
use crate::docs_rs::{DocsRsClient, SourceError};
use crate::domain::{CrateName, CrateVersion, DomainError, VersionSpec};
use crate::query::{self, IncludeSection, ItemSelector, QueryError};
use crate::rustdoc::Crate;
use crate::search::{
    self, DEFAULT_SEARCH_LIMIT, ItemKindFilter, SearchCache, SearchError, SearchItemsParams,
    SearchQuery,
};
use crate::source::{self, DEFAULT_CONTEXT_LINES, SourceReadError};
use crate::surface;
use rmcp::ErrorData;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CompleteRequestParams, CompleteResult,
    Implementation, ListResourceTemplatesResult, ListResourcesResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer, ServerInitializeError};
use rmcp::{ServerHandler, ServiceExt as _, schemars, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use thiserror::Error;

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
}

/// Wire parameters for the `get_item` tool (shared by MCP and CLI `call`).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct GetItemParams {
    /// Crate name on crates.io (for example `"serde"`).
    #[serde(rename = "crate")]
    pub crate_name: String,
    /// Exact version (`"1.0.219"`), semver requirement (`"^1.0"`), or `"latest"` (default: `"latest"`).
    pub version: Option<String>,
    /// Rust item path (for example `"serde::de::Deserialize"`) or item ID (`"75"` / `"#75"`). Mutually exclusive with `items`.
    pub path: Option<String>,
    /// Batch of Rust item paths or item IDs to look up in one call. Mutually exclusive with `path`.
    pub items: Option<Vec<String>>,
    /// Sections to include (`"signature"`, `"docs"`, `"methods"`, `"source"`). Defaults to `["signature", "docs", "methods"]`.
    pub include: Option<Vec<IncludeSection>>,
    /// Extra context lines before and after the item when `"source"` is included (default: `3`).
    pub context_lines: Option<usize>,
}

/// MCP `ServerHandler` exposing the `rust-docs-mcp` tools.
#[derive(Clone)]
pub struct McpServer {
    cache: Arc<DocsCache>,
    search: Arc<SearchCache>,
    source: DocsRsClient,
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
    ) -> Result<String, String> {
        crate::overview::crate_overview(&self.cache, &self.source, params).await
    }

    /// Search or browse items in a crate using an in-memory fuzzy/exact index; caches crates.io misses on first use.
    #[tool]
    pub async fn search_items(
        &self,
        Parameters(params): Parameters<SearchItemsParams>,
    ) -> Result<String, String> {
        self.run_search(params).await.map_err(|e| e.to_string())
    }
}

struct LoadedCrate {
    name: CrateName,
    version: CrateVersion,
    krate: Arc<Crate>,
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
        let kind: Option<ItemKindFilter> = params.kind.as_deref().map(str::parse).transpose()?;
        let loaded = self
            .load_crate(&params.crate_name, params.version.as_deref())
            .await?;
        let index = self.search.get_or_build(&loaded.krate, &loaded.name);
        let results = index.search(&SearchQuery {
            query: params.query.as_deref(),
            mode: params.mode.unwrap_or_default(),
            kind,
            path_filter: params.path.as_deref(),
            limit: params.limit.unwrap_or(DEFAULT_SEARCH_LIMIT),
        })?;
        Ok(search::format_results(
            &loaded.name,
            &loaded.version,
            params.query.as_deref(),
            &results,
        ))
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
        let selectors: Vec<ItemSelector> = raw_targets
            .iter()
            .map(|raw| raw.parse())
            .collect::<Result<_, _>>()?;
        let loaded = self
            .load_crate(&params.crate_name, params.version.as_deref())
            .await?;

        let default_sections = IncludeSection::default_set();
        let sections = params.include.as_deref().unwrap_or(&default_sections);
        let want_source = sections.contains(&IncludeSection::Source);
        let source_only = want_source && sections.iter().all(|s| *s == IncludeSection::Source);
        let ctx_lines = params.context_lines.unwrap_or(DEFAULT_CONTEXT_LINES);
        let source_root = want_source
            .then(|| {
                let cached = self
                    .cache
                    .crate_json_path(&loaded.name, &loaded.version)
                    .with_file_name("source");
                source::find_source_root(
                    &cached,
                    source::default_cargo_home().as_deref(),
                    &loaded.name,
                    &loaded.version,
                )
            })
            .flatten();

        let is_batch = selectors.len() > 1;
        let mut blocks = Vec::with_capacity(selectors.len());
        let mut canonical_paths = Vec::with_capacity(selectors.len());
        let mut first_err: Option<ToolError> = None;
        let mut any_ok = false;

        for selector in &selectors {
            let res: Result<(String, String), ToolError> =
                query::resolve_selector(&loaded.krate, &loaded.name, &loaded.version, selector)
                    .map_err(ToolError::from)
                    .and_then(|resolved| {
                        let mut md = query::render_item(
                            &loaded.krate,
                            &loaded.name,
                            &loaded.version,
                            &resolved,
                            sections,
                        );
                        if want_source {
                            match source::read_item_source(
                                source_root.as_deref(),
                                resolved.item.span.as_ref(),
                                &loaded.name,
                                &loaded.version,
                                ctx_lines,
                            ) {
                                Ok(src) => md.push_str(&format!("\n\n{src}")),
                                Err(err) if source_only => return Err(err.into()),
                                Err(err) => md.push_str(&format!(
                                    "\n\n## Source\n\n*Source unavailable: {err}*"
                                )),
                            }
                        }
                        Ok((resolved.path, md))
                    });
            match res {
                Ok((path, md)) => {
                    any_ok = true;
                    canonical_paths.push(path);
                    blocks.push(md);
                }
                Err(err) if !is_batch => return Err(err),
                Err(err) => {
                    blocks.push(format!("# {selector}\n\n*Error: {err}*"));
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
            crate_name: loaded.name,
            version: loaded.version,
            canonical_paths,
            markdown: blocks.join("\n\n---\n\n"),
        })
    }

    async fn load_crate(
        &self,
        raw_crate: &str,
        raw_version: Option<&str>,
    ) -> Result<LoadedCrate, ToolError> {
        let name: CrateName = raw_crate.parse()?;
        let spec: VersionSpec = raw_version.map_or(Ok(VersionSpec::Latest), str::parse)?;
        let version = self.resolve_version(&name, &spec).await?;
        let krate = self
            .cache
            .get_or_load(&name, &version, || async {
                self.source
                    .fetch_rustdoc_json(&name, &version)
                    .await
                    .map_err(ToolError::from)
            })
            .await?;
        Ok(LoadedCrate {
            name,
            version,
            krate,
        })
    }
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
