//! Shared documentation lookup service backing both the MCP server and CLI.

use crate::cache::{CacheError, DocsCache};
use crate::docs_rs::{CrateSource, SourceError};
use crate::domain::{CrateName, DomainError, ItemPath, VersionSpec};
use crate::query::{self, IncludeSection, QueryError};
use std::sync::Arc;
use thiserror::Error;

/// Errors returned by [`DocsService`] operations.
#[derive(Debug, Error)]
pub enum ServiceError {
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

/// Validated input for [`DocsService::get_item`].
#[derive(Debug, Clone)]
pub struct GetItemRequest {
    /// Crate name on crates.io.
    pub crate_name: CrateName,
    /// Exact version, semver requirement, or `latest`.
    pub version: VersionSpec,
    /// Rust item path to inspect.
    pub path: ItemPath,
    /// Markdown sections to include in the response.
    pub include: Vec<IncludeSection>,
}

/// Coordinates version resolution, caching, rustdoc parsing, and item rendering.
pub struct DocsService {
    cache: DocsCache,
    source: Arc<dyn CrateSource>,
}

impl DocsService {
    /// Creates a new service backed by `cache` and `source`.
    pub fn new(cache: DocsCache, source: Arc<dyn CrateSource>) -> Self {
        Self { cache, source }
    }

    /// Resolves `request`, loads the crate from cache or docs.rs, and renders
    /// the requested item as compact Markdown.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] if version resolution, fetching, caching,
    /// parsing, or item lookup fails.
    pub async fn get_item(&self, request: GetItemRequest) -> Result<String, ServiceError> {
        let resolved_version = self
            .source
            .resolve_version(&request.crate_name, &request.version)
            .await?;

        let source = Arc::clone(&self.source);
        let crate_name = request.crate_name.clone();
        let version_for_fetch = resolved_version.clone();

        let krate = self
            .cache
            .get_or_load(&request.crate_name, &resolved_version, || async move {
                source
                    .fetch_rustdoc_json(&crate_name, &version_for_fetch)
                    .await
                    .map_err(ServiceError::from)
            })
            .await?;

        let resolved_item = query::resolve_item(
            &krate,
            &request.crate_name,
            &resolved_version,
            &request.path,
        )?;

        let sections: &[IncludeSection] = if request.include.is_empty() {
            &IncludeSection::default_set()
        } else {
            &request.include
        };

        Ok(query::render_item(
            &krate,
            &request.crate_name,
            &resolved_version,
            &resolved_item,
            sections,
        ))
    }
}
