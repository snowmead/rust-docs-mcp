//! crates.io version resolution and docs.rs prebuilt rustdoc JSON fetching.

use crate::domain::{CrateName, CrateVersion, VersionSpec};
use reqwest::StatusCode;
use semver::Version;
use serde::Deserialize;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use thiserror::Error;

const DEFAULT_INDEX_BASE_URL: &str = "https://index.crates.io";
const DEFAULT_DOCS_BASE_URL: &str = "https://docs.rs";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Boxed `Send` future used by [`CrateSource`] for dynamic dispatch.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Errors produced while resolving crate versions or fetching rustdoc JSON.
#[derive(Debug, Error)]
pub enum SourceError {
    /// Failed to build the HTTP client.
    #[error("failed to initialize HTTP client: {0}")]
    HttpClientInit(#[source] reqwest::Error),
    /// Network or transport failure talking to crates.io or docs.rs.
    #[error("HTTP request to `{url}` failed: {source}")]
    HttpRequest {
        /// Request URL.
        url: String,
        /// Underlying reqwest error.
        #[source]
        source: reqwest::Error,
    },
    /// Unexpected non-success HTTP status code.
    #[error("HTTP request to `{url}` returned status {status}")]
    HttpStatus {
        /// Request URL.
        url: String,
        /// Returned HTTP status code.
        status: StatusCode,
    },
    /// Crate was not found in the crates.io sparse index.
    #[error("crate `{crate_name}` was not found on crates.io")]
    CrateNotFound {
        /// Missing crate name.
        crate_name: CrateName,
    },
    /// No non-yanked crate version matched the requested version spec.
    #[error("no non-yanked version of `{crate_name}` matches `{spec}`")]
    VersionNotFound {
        /// Requested crate name.
        crate_name: CrateName,
        /// Unmatched version selector.
        spec: VersionSpec,
    },
    /// docs.rs does not serve prebuilt rustdoc JSON for this crate version.
    #[error(
        "docs.rs has no prebuilt rustdoc JSON for `{crate_name}` {version} \
         (docs.rs serves rustdoc JSON for releases built since 2025-05-23, \
         or the docs.rs build may have failed)"
    )]
    DocsRsUnavailable {
        /// Requested crate name.
        crate_name: CrateName,
        /// Resolved crate version.
        version: CrateVersion,
    },
}

/// Dependency boundary for resolving crate versions and downloading rustdoc JSON.
pub trait CrateSource: Send + Sync {
    /// Resolves a [`VersionSpec`] into a concrete [`CrateVersion`].
    fn resolve_version<'a>(
        &'a self,
        name: &'a CrateName,
        spec: &'a VersionSpec,
    ) -> BoxFuture<'a, Result<CrateVersion, SourceError>>;

    /// Downloads raw (possibly zstd-compressed) rustdoc JSON bytes for `(name, version)`.
    fn fetch_rustdoc_json<'a>(
        &'a self,
        name: &'a CrateName,
        version: &'a CrateVersion,
    ) -> BoxFuture<'a, Result<Vec<u8>, SourceError>>;
}

/// HTTP source backed by the crates.io sparse index and docs.rs rustdoc JSON endpoint.
pub struct DocsRsClient {
    client: reqwest::Client,
    index_base_url: String,
    docs_base_url: String,
}

impl DocsRsClient {
    /// Creates a client pointing at `index.crates.io` and `docs.rs`.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError::HttpClientInit`] if the TLS/HTTP client cannot be built.
    pub fn new() -> Result<Self, SourceError> {
        let user_agent = format!(
            "{}/{} (+{})",
            env!("CARGO_PKG_NAME"),
            env!("CARGO_PKG_VERSION"),
            env!("CARGO_PKG_REPOSITORY")
        );
        let client = reqwest::Client::builder()
            .user_agent(user_agent)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(SourceError::HttpClientInit)?;
        Ok(Self {
            client,
            index_base_url: DEFAULT_INDEX_BASE_URL.to_owned(),
            docs_base_url: DEFAULT_DOCS_BASE_URL.to_owned(),
        })
    }
}

impl CrateSource for DocsRsClient {
    fn resolve_version<'a>(
        &'a self,
        name: &'a CrateName,
        spec: &'a VersionSpec,
    ) -> BoxFuture<'a, Result<CrateVersion, SourceError>> {
        Box::pin(async move {
            if let VersionSpec::Exact(version) = spec {
                return Ok(CrateVersion::new(version.clone()));
            }

            let url = format!("{}/{}", self.index_base_url, name.sparse_index_path());
            let resp =
                self.client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|source| SourceError::HttpRequest {
                        url: url.clone(),
                        source,
                    })?;

            if resp.status() == StatusCode::NOT_FOUND {
                return Err(SourceError::CrateNotFound {
                    crate_name: name.clone(),
                });
            }
            if !resp.status().is_success() {
                return Err(SourceError::HttpStatus {
                    url,
                    status: resp.status(),
                });
            }

            let body = resp
                .text()
                .await
                .map_err(|source| SourceError::HttpRequest { url, source })?;
            resolve_from_index_lines(&body, spec, name)
        })
    }

    fn fetch_rustdoc_json<'a>(
        &'a self,
        name: &'a CrateName,
        version: &'a CrateVersion,
    ) -> BoxFuture<'a, Result<Vec<u8>, SourceError>> {
        Box::pin(async move {
            let url = format!("{}/crate/{}/{}/json", self.docs_base_url, name, version);
            let resp =
                self.client
                    .get(&url)
                    .send()
                    .await
                    .map_err(|source| SourceError::HttpRequest {
                        url: url.clone(),
                        source,
                    })?;

            if matches!(resp.status(), StatusCode::NOT_FOUND | StatusCode::GONE) {
                return Err(SourceError::DocsRsUnavailable {
                    crate_name: name.clone(),
                    version: version.clone(),
                });
            }
            if !resp.status().is_success() {
                return Err(SourceError::HttpStatus {
                    url,
                    status: resp.status(),
                });
            }

            let bytes = resp
                .bytes()
                .await
                .map_err(|source| SourceError::HttpRequest { url, source })?;
            Ok(bytes.to_vec())
        })
    }
}

#[derive(Deserialize)]
struct SparseIndexEntry {
    vers: String,
    #[serde(default)]
    yanked: bool,
}

/// Resolves `spec` against newline-delimited crates.io sparse index JSON records.
pub(crate) fn resolve_from_index_lines(
    body: &str,
    spec: &VersionSpec,
    crate_name: &CrateName,
) -> Result<CrateVersion, SourceError> {
    let mut versions: Vec<Version> = body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<SparseIndexEntry>(line).ok())
        .filter(|entry| !entry.yanked)
        .filter_map(|entry| Version::parse(&entry.vers).ok())
        .collect();

    versions.sort();

    let picked = match spec {
        VersionSpec::Exact(exact) => versions.into_iter().find(|v| v == exact),
        VersionSpec::Latest => versions
            .iter()
            .rev()
            .find(|v| v.pre.is_empty())
            .or_else(|| versions.last())
            .cloned(),
        VersionSpec::Req(req) => versions.into_iter().rev().find(|v| req.matches(v)),
    };

    picked
        .map(CrateVersion::new)
        .ok_or_else(|| SourceError::VersionNotFound {
            crate_name: crate_name.clone(),
            spec: spec.clone(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_INDEX: &str = r#"{"vers":"1.0.218","yanked":false}
{"vers":"1.0.219","yanked":false}
{"vers":"1.0.220","yanked":true}
{"vers":"1.1.0-alpha.1","yanked":false}
"#;

    #[test]
    fn resolves_latest_skipping_yanked_and_prerelease() {
        let name: CrateName = "serde".parse().unwrap();
        let resolved = resolve_from_index_lines(SAMPLE_INDEX, &VersionSpec::Latest, &name).unwrap();
        assert_eq!(resolved.to_string(), "1.0.219");
    }

    #[test]
    fn resolves_semver_requirement() {
        let name: CrateName = "serde".parse().unwrap();
        let spec: VersionSpec = "<1.0.219".parse().unwrap();
        let resolved = resolve_from_index_lines(SAMPLE_INDEX, &spec, &name).unwrap();
        assert_eq!(resolved.to_string(), "1.0.218");
    }

    #[test]
    fn falls_back_to_prerelease_when_no_stable_exists() {
        let name: CrateName = "demo".parse().unwrap();
        let index = r#"{"vers":"0.1.0-rc.1","yanked":false}"#;
        let resolved = resolve_from_index_lines(index, &VersionSpec::Latest, &name).unwrap();
        assert_eq!(resolved.to_string(), "0.1.0-rc.1");
    }
}
