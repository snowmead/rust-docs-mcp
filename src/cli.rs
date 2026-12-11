//! Command-line interface for running the MCP server or invoking tools once.

use crate::cache::{self, CacheError, DocsCache};
use crate::docs_rs::{DocsRsClient, SourceError};
use crate::mcp::{self, GetItemParams, McpError};
use crate::service::{DocsService, GetItemRequest, ServiceError};
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use std::sync::Arc;
use thiserror::Error;
use tracing_subscriber::EnvFilter;

/// Errors returned from top-level CLI execution.
#[derive(Debug, Error)]
pub enum CliError {
    /// Failed to locate or open the cache directory.
    #[error(transparent)]
    Cache(#[from] CacheError),
    /// Failed to initialize the docs.rs HTTP client.
    #[error(transparent)]
    Source(#[from] SourceError),
    /// Failed to parse JSON tool parameters.
    #[error("invalid JSON in --params: {0}")]
    InvalidParamsJson(#[from] serde_json::Error),
    /// Tool execution failed.
    #[error(transparent)]
    Service(#[from] ServiceError),
    /// MCP server failed.
    #[error(transparent)]
    Mcp(#[from] McpError),
}

/// CLI arguments for `rust-docs-mcp`.
#[derive(Debug, Parser)]
#[command(
    name = "rust-docs-mcp",
    version,
    about = "MCP server for Rust crate documentation"
)]
pub struct Cli {
    /// Override the on-disk cache directory.
    #[arg(long, env = "RUST_DOCS_MCP_CACHE_DIR", global = true)]
    pub cache_dir: Option<PathBuf>,

    /// Subcommand to execute (defaults to `serve`).
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Supported CLI subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the MCP server over stdio (default when no subcommand is passed).
    Serve,
    /// Invoke a single tool and print its Markdown output to stdout.
    Call {
        /// Tool name to invoke.
        #[arg(value_enum)]
        tool: ToolName,
        /// JSON object of tool arguments.
        #[arg(long, default_value = "{}")]
        params: String,
    },
}

/// Tools available via `rust-docs-mcp call <tool>`.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ToolName {
    /// Look up a Rust item by path (`get_item` or `get-item`).
    #[value(name = "get_item", alias = "get-item")]
    GetItem,
}

/// Executes the parsed CLI command.
///
/// # Errors
///
/// Returns [`CliError`] if setup, parameter parsing, tool execution, or the
/// MCP server fails.
pub async fn run(cli: Cli) -> Result<(), CliError> {
    init_tracing();

    let cache_dir = match cli.cache_dir {
        Some(dir) => dir,
        None => cache::default_cache_dir()?,
    };
    let source = Arc::new(DocsRsClient::new()?);
    let service = Arc::new(DocsService::new(DocsCache::new(cache_dir), source));

    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            mcp::serve_stdio(service).await?;
            Ok(())
        }
        Command::Call { tool, params } => {
            let output = dispatch_call(&service, tool, &params).await?;
            println!("{output}");
            Ok(())
        }
    }
}

async fn dispatch_call(
    service: &DocsService,
    tool: ToolName,
    params_json: &str,
) -> Result<String, CliError> {
    match tool {
        ToolName::GetItem => {
            let params: GetItemParams = serde_json::from_str(params_json)?;
            let request = GetItemRequest::try_from(params).map_err(ServiceError::from)?;
            Ok(service.get_item(request).await?)
        }
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}
