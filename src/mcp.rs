//! MCP stdio server built on `rmcp 3.13`.

use crate::cache::{CacheError, DocsCache};
use crate::docs_rs::{DocsRsClient, SourceError};
use crate::domain::{CrateName, DomainError, ItemPath, VersionSpec};
use crate::query::{self, IncludeSection, QueryError};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::service::ServerInitializeError;
use rmcp::{ServerHandler, ServiceExt as _, schemars, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use thiserror::Error;

const SERVER_INSTRUCTIONS: &str = "Look up Rust crate documentation from docs.rs prebuilt rustdoc JSON. \
Call get_item with a crate name, optional version (exact semver, requirement, or latest), \
and a Rust item path such as serde::de::Deserialize.";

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
    /// Rust item path (for example `"serde::de::Deserialize"` or `"de::Deserialize"`).
    pub path: String,
    /// Sections to include (`"signature"`, `"docs"`, `"methods"`). Defaults to all three.
    pub include: Option<Vec<IncludeSection>>,
}

/// MCP `ServerHandler` exposing the `rust-docs-mcp` tools.
#[derive(Clone)]
pub struct McpServer {
    cache: Arc<DocsCache>,
    source: DocsRsClient,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl McpServer {
    /// Creates an MCP server backed by `cache` and `source`.
    pub fn new(cache: DocsCache, source: DocsRsClient) -> Self {
        Self {
            cache: Arc::new(cache),
            source,
            tool_router: Self::tool_router(),
        }
    }

    /// Look up a Rust item by its path in a crates.io crate and return compact Markdown with signature, docs, and methods.
    #[tool(
        title = "Get Rust Item Documentation",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn get_item(
        &self,
        Parameters(params): Parameters<GetItemParams>,
    ) -> Result<String, String> {
        self.lookup_item(params)
            .await
            .map_err(|err| err.to_string())
    }

    /// Get a compact crate overview with its module tree (`structure`), `features`, direct `deps`, and local dependency `tree`.
    #[tool(
        title = "Get Rust Crate Overview",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn crate_overview(
        &self,
        Parameters(params): Parameters<crate::overview::CrateOverviewParams>,
    ) -> Result<String, String> {
        crate::overview::crate_overview(&self.cache, &self.source, params).await
    }
}

impl McpServer {
    /// Executes `get_item` returning a typed [`ToolError`].
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] if input validation, version resolution, fetching,
    /// caching, parsing, or item lookup fails.
    pub async fn lookup_item(&self, params: GetItemParams) -> Result<String, ToolError> {
        let crate_name: CrateName = params.crate_name.parse()?;
        let version: VersionSpec = match params.version.as_deref() {
            Some(raw) => raw.parse()?,
            None => VersionSpec::Latest,
        };
        let path: ItemPath = params.path.parse()?;
        let resolved_version = self
            .cache
            .resolve_version(&crate_name, &version, || async {
                self.source
                    .resolve_version(&crate_name, &version)
                    .await
                    .map_err(ToolError::from)
            })
            .await?;

        let krate = self
            .cache
            .get_or_load(&crate_name, &resolved_version, || async {
                self.source
                    .fetch_rustdoc_json(&crate_name, &resolved_version)
                    .await
                    .map_err(ToolError::from)
            })
            .await?;

        let resolved_item = query::resolve_item(&krate, &crate_name, &resolved_version, &path)?;
        let default_sections = IncludeSection::default_set();
        let sections = params.include.as_deref().unwrap_or(&default_sections);
        Ok(query::render_item(
            &krate,
            &crate_name,
            &resolved_version,
            &resolved_item,
            sections,
        ))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        let implementation = Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
            .with_title("Rust Docs MCP");
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(implementation)
            .with_instructions(SERVER_INSTRUCTIONS)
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
