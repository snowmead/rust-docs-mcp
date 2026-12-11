//! MCP stdio server built on `rmcp 3.13`.

use crate::domain::{CrateName, DomainError, ItemPath, VersionSpec};
use crate::query::IncludeSection;
use crate::service::{DocsService, GetItemRequest};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorData, Implementation, ServerCapabilities, ServerConfig,
};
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
    Initialize(String),
    /// Server task terminated with an error.
    #[error("MCP server task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
}

/// Wire parameters for the `get_item` tool (shared by MCP and CLI `call`).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct GetItemParams {
    /// Crate name on crates.io (for example `"serde"`).
    #[serde(rename = "crate")]
    #[schemars(description = "Crate name on crates.io, for example \"serde\".")]
    pub crate_name: String,
    /// Exact version (`"1.0.219"`), semver requirement (`"^1.0"`), or `"latest"`.
    #[serde(default)]
    #[schemars(
        description = "Exact semver (\"1.0.219\"), semver requirement (\"^1.0\"), or \"latest\" (default: \"latest\")."
    )]
    pub version: Option<String>,
    /// Rust item path (for example `"serde::de::Deserialize"` or `"de::Deserialize"`).
    #[schemars(
        description = "Rust item path, for example \"serde::de::Deserialize\" or \"de::Deserialize\"."
    )]
    pub path: String,
    /// Sections to include (`signature`, `docs`, `methods`). Defaults to all three.
    #[serde(default)]
    #[schemars(
        description = "Sections to include: \"signature\", \"docs\", \"methods\" (defaults to all three)."
    )]
    pub include: Option<Vec<IncludeSection>>,
}

impl TryFrom<GetItemParams> for GetItemRequest {
    type Error = DomainError;

    fn try_from(params: GetItemParams) -> Result<Self, Self::Error> {
        let crate_name: CrateName = params.crate_name.parse()?;
        let version: VersionSpec = match params.version.as_deref() {
            Some(raw) => raw.parse()?,
            None => VersionSpec::Latest,
        };
        let path: ItemPath = params.path.parse()?;
        let include = params
            .include
            .unwrap_or_else(|| IncludeSection::default_set().to_vec());
        Ok(Self {
            crate_name,
            version,
            path,
            include,
        })
    }
}

/// MCP `ServerHandler` exposing the `rust-docs-mcp` tools.
#[derive(Clone)]
pub struct McpServer {
    service: Arc<DocsService>,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl McpServer {
    /// Creates an MCP server wrapping `service`.
    pub fn new(service: Arc<DocsService>) -> Self {
        Self {
            service,
            tool_router: Self::tool_router(),
        }
    }

    /// Looks up a Rust item by path and returns compact Markdown documentation.
    #[tool(
        name = "get_item",
        title = "Get Rust Item Documentation",
        description = "Look up a Rust item by its path in a crates.io crate and return compact Markdown with signature, docs, and methods.",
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
    ) -> Result<CallToolResult, ErrorData> {
        let request = match GetItemRequest::try_from(params) {
            Ok(req) => req,
            Err(err) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    err.to_string(),
                )]));
            }
        };

        match self.service.get_item(request).await {
            Ok(markdown) => Ok(CallToolResult::success(vec![ContentBlock::text(markdown)])),
            Err(err) => Ok(CallToolResult::error(vec![ContentBlock::text(
                err.to_string(),
            )])),
        }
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
pub async fn serve_stdio(service: Arc<DocsService>) -> Result<(), McpError> {
    let server = McpServer::new(service);
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|err| McpError::Initialize(err.to_string()))?;
    let _quit_reason = running.waiting().await?;
    Ok(())
}
