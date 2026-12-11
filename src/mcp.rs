//! MCP stdio server built on `rmcp 3.13`.

use crate::cache::{CacheError, DocsCache};
use crate::cache_tools::{
    self, CacheCrateParams, CacheStatusParams, RemoveCrateParams, SourceParam,
};
use crate::docs_rs::{DocsRsClient, SourceError};
use crate::domain::{CrateName, CrateVersion, DomainError, ItemPath, VersionSpec};
use crate::query::{self, IncludeSection, QueryError};
use crate::sources::{self, Source, SourceLoadError};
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
    /// Explicit Git or Path source lookup failed.
    #[error(transparent)]
    SourceLoad(#[from] SourceLoadError),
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
    /// Rust item path (for example `"serde::de::Deserialize"` or `"de::Deserialize"`).
    pub path: String,
    /// Sections to include (`"signature"`, `"docs"`, `"methods"`). Defaults to all three.
    pub include: Option<Vec<IncludeSection>>,
    /// Optional explicit source (`registry`, `git`, or `path`) to address cached Git or Path entries.
    #[serde(default)]
    pub source: Option<SourceParam>,
    /// Optional workspace member name when reading a multi-crate Git or Path workspace.
    #[serde(default)]
    pub member: Option<String>,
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

    /// Look up a Rust item by its path in a crates.io crate and return compact Markdown with signature, docs, and methods.
    #[tool]
    pub async fn get_item(
        &self,
        Parameters(params): Parameters<GetItemParams>,
    ) -> Result<CallToolResult, String> {
        let rendered = self
            .resolve_and_render_item(params)
            .await
            .map_err(|err| err.to_string())?;
        let link = surface::item_resource_link(
            &rendered.crate_name,
            &rendered.version,
            &rendered.canonical_path,
        );
        Ok(surface::markdown_result(rendered.markdown, vec![link]))
    }

    /// Get a compact crate overview with its module tree (`structure`), `features`, direct `deps`, and local dependency `tree`.
    #[tool]
    pub async fn crate_overview(
        &self,
        Parameters(params): Parameters<crate::overview::CrateOverviewParams>,
    ) -> Result<String, String> {
        crate::overview::crate_overview(&self.cache, &self.source, params).await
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

struct RenderedItem {
    crate_name: CrateName,
    version: CrateVersion,
    canonical_path: String,
    markdown: String,
}

impl McpServer {
    /// Executes `get_item` returning a typed [`ToolError`].
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] if input validation, version resolution, fetching,
    /// caching, parsing, or item lookup fails.
    pub async fn lookup_item(&self, params: GetItemParams) -> Result<String, ToolError> {
        self.resolve_and_render_item(params)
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

    async fn resolve_and_render_item(
        &self,
        params: GetItemParams,
    ) -> Result<RenderedItem, ToolError> {
        let crate_name: CrateName = params.crate_name.parse()?;
        let path: ItemPath = params.path.parse()?;
        if let Some(m) = params.member.as_deref() {
            crate::cache::validate_member_name(m)?;
        }
        let explicit = params
            .source
            .map(cache_tools::parse_source_param)
            .transpose()?;

        let (resolved_version, krate) = match explicit {
            Some(
                ref src @ (Source::Git {
                    url: _,
                    reference: _,
                    name: _,
                }
                | Source::Path { path: _, name: _ }),
            ) => {
                let (slot, member, ver) = sources::resolve_cached_source(
                    &self.cache,
                    src,
                    &crate_name,
                    params.member.as_deref(),
                )?;
                let krate = self
                    .cache
                    .get_cached_slot(&slot, member.as_deref(), None)
                    .await
                    .ok_or_else(|| {
                        SourceLoadError::Invalid(format!(
                            "cached docs not found for `{crate_name}` in requested source; call `cache_crate` first"
                        ))
                    })?;
                (ver, krate)
            }
            Some(Source::Registry {
                name: reg_name,
                version: reg_spec,
            }) => {
                let ver = self.resolve_version(&reg_name, &reg_spec).await?;
                let krate = self
                    .cache
                    .get_or_load(&reg_name, &ver, || async {
                        self.source
                            .fetch_rustdoc_json(&reg_name, &ver)
                            .await
                            .map_err(ToolError::from)
                    })
                    .await?;
                (ver, krate)
            }
            None => {
                let version: VersionSpec = match params.version.as_deref() {
                    Some(raw) => raw.parse()?,
                    None => VersionSpec::Latest,
                };
                let ver = self.resolve_version(&crate_name, &version).await?;
                let krate = self
                    .cache
                    .get_or_load(&crate_name, &ver, || async {
                        self.source
                            .fetch_rustdoc_json(&crate_name, &ver)
                            .await
                            .map_err(ToolError::from)
                    })
                    .await?;
                (ver, krate)
            }
        };

        let resolved_item = query::resolve_item(&krate, &crate_name, &resolved_version, &path)?;
        let default_sections = IncludeSection::default_set();
        let sections = params.include.as_deref().unwrap_or(&default_sections);
        let markdown = query::render_item(
            &krate,
            &crate_name,
            &resolved_version,
            &resolved_item,
            sections,
        );
        Ok(RenderedItem {
            crate_name,
            version: resolved_version,
            canonical_path: resolved_item.path,
            markdown,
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
