//! crates.io version resolution and docs.rs prebuilt rustdoc JSON fetching.

use crate::domain::{CrateName, CrateVersion, VersionSpec};
use reqwest::StatusCode;
use semver::Version;
use serde::Deserialize;
use std::time::Duration;
use thiserror::Error;

const INDEX_BASE_URL: &str = "https://index.crates.io";
const DOCS_BASE_URL: &str = "https://docs.rs";
const CRATE_ARCHIVE_BASE_URL: &str = "https://static.crates.io/crates";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_INDEX_BYTES: u64 = 32 * 1024 * 1024;
const MAX_RUSTDOC_RESPONSE_BYTES: u64 = 512 * 1024 * 1024;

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
    /// Response body exceeded the configured safety byte cap.
    #[error("HTTP response from `{url}` exceeded {limit_bytes} bytes")]
    ResponseTooLarge {
        /// Request URL.
        url: String,
        /// Configured byte ceiling.
        limit_bytes: u64,
    },
    /// Crate was not found in the crates.io sparse index.
    #[error("crate `{crate_name}` was not found on crates.io{}", not_found_hint(.crate_name))]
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
         or the docs.rs build may have failed); call `cache_crate` to build the docs \
         of this release locally, or ask for another version"
    )]
    DocsRsUnavailable {
        /// Requested crate name.
        crate_name: CrateName,
        /// Resolved crate version.
        version: CrateVersion,
    },
}

/// HTTP source backed by the crates.io sparse index and docs.rs rustdoc JSON endpoint.
#[derive(Clone)]
pub struct DocsRsClient {
    client: reqwest::Client,
    endpoints: Endpoints,
}

/// Base URLs that a [`DocsRsClient`] fetches from, without trailing slashes.
#[derive(Debug, Clone)]
pub struct Endpoints {
    /// crates.io sparse index, such as `https://index.crates.io`.
    pub index: String,
    /// docs.rs, such as `https://docs.rs`.
    pub docs: String,
    /// `.crate` archive downloads, such as `https://static.crates.io/crates`.
    pub archive: String,
}

impl DocsRsClient {
    /// Creates a client pointing at `index.crates.io` and `docs.rs`.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError::HttpClientInit`] if the TLS/HTTP client cannot be built.
    pub fn new() -> Result<Self, SourceError> {
        Self::with_endpoints(Endpoints {
            index: INDEX_BASE_URL.to_owned(),
            docs: DOCS_BASE_URL.to_owned(),
            archive: CRATE_ARCHIVE_BASE_URL.to_owned(),
        })
    }

    /// Creates a client that fetches from custom [`Endpoints`].
    ///
    /// # Errors
    ///
    /// Returns [`SourceError::HttpClientInit`] if the TLS/HTTP client cannot be built.
    pub fn with_endpoints(endpoints: Endpoints) -> Result<Self, SourceError> {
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
        Ok(Self { client, endpoints })
    }

    /// Returns the `.crate` archive download URL for `(name, version)`.
    pub(crate) fn crate_archive_url(&self, name: &CrateName, version: &CrateVersion) -> String {
        format!("{}/{name}/{name}-{version}.crate", self.endpoints.archive)
    }

    /// Returns the underlying configured HTTP client for registry archive downloads.
    pub(crate) fn http_client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Resolves a [`VersionSpec`] into a concrete [`CrateVersion`].
    ///
    /// # Errors
    ///
    /// Returns [`SourceError`] if the sparse-index request fails or no version matches.
    pub async fn resolve_version(
        &self,
        name: &CrateName,
        spec: &VersionSpec,
    ) -> Result<CrateVersion, SourceError> {
        resolve_from_index_lines(&self.sparse_index(name).await?, spec, name)
    }

    /// Fetches the SHA-256 hex checksum for `(name, version)` from the crates.io sparse index.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError`] if the sparse-index request fails or the version is missing.
    pub(crate) async fn fetch_crate_checksum(
        &self,
        name: &CrateName,
        version: &CrateVersion,
    ) -> Result<String, SourceError> {
        parse_checksum_from_index(&self.sparse_index(name).await?, name, version)
    }

    /// Fetches the newline-delimited crates.io sparse index file for `name`.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError::CrateNotFound`] on HTTP 404, or another [`SourceError`] if the
    /// request fails or the body exceeds the index byte cap.
    pub(crate) async fn sparse_index(&self, name: &CrateName) -> Result<String, SourceError> {
        let url = format!("{}/{}", self.endpoints.index, name.sparse_index_path());
        let bytes = self
            .get_bytes(url, MAX_INDEX_BYTES, |status| {
                (status == StatusCode::NOT_FOUND).then(|| SourceError::CrateNotFound {
                    crate_name: name.clone(),
                })
            })
            .await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Downloads raw (possibly zstd-compressed) rustdoc JSON bytes for `(name, version)`.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError`] if the docs.rs request fails or docs.rs serves no JSON.
    pub async fn fetch_rustdoc_json(
        &self,
        name: &CrateName,
        version: &CrateVersion,
    ) -> Result<Vec<u8>, SourceError> {
        let url = format!("{}/crate/{name}/{version}/json", self.endpoints.docs);
        self.get_bytes(url, MAX_RUSTDOC_RESPONSE_BYTES, |status| {
            matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE).then(|| {
                SourceError::DocsRsUnavailable {
                    crate_name: name.clone(),
                    version: version.clone(),
                }
            })
        })
        .await
    }

    async fn get_bytes(
        &self,
        url: String,
        max_bytes: u64,
        on_status: impl FnOnce(StatusCode) -> Option<SourceError>,
    ) -> Result<Vec<u8>, SourceError> {
        let mut resp =
            self.client
                .get(&url)
                .send()
                .await
                .map_err(|source| SourceError::HttpRequest {
                    url: url.clone(),
                    source,
                })?;
        let status = resp.status();
        if let Some(err) = on_status(status) {
            return Err(err);
        }
        if !status.is_success() {
            return Err(SourceError::HttpStatus { url, status });
        }
        if resp.content_length().is_some_and(|n| n > max_bytes) {
            return Err(SourceError::ResponseTooLarge {
                url,
                limit_bytes: max_bytes,
            });
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|source| SourceError::HttpRequest {
                url: url.clone(),
                source,
            })?
        {
            if (buf.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
                return Err(SourceError::ResponseTooLarge {
                    url,
                    limit_bytes: max_bytes,
                });
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }
}

#[derive(Deserialize)]
struct SparseIndexEntry {
    vers: String,
    #[serde(default)]
    yanked: bool,
    #[serde(default)]
    cksum: Option<String>,
}

pub(crate) fn parse_checksum_from_index(
    body: &str,
    crate_name: &CrateName,
    version: &CrateVersion,
) -> Result<String, SourceError> {
    let target = version.to_string();
    body.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<SparseIndexEntry>(line).ok())
        .find(|entry| entry.vers == target)
        .and_then(|entry| entry.cksum)
        .filter(|c| !c.trim().is_empty())
        .ok_or_else(|| SourceError::VersionNotFound {
            crate_name: crate_name.clone(),
            spec: VersionSpec::Exact(version.as_semver().clone()),
        })
}

/// Resolves `spec` against newline-delimited crates.io sparse index JSON records.
pub(crate) fn resolve_from_index_lines(
    body: &str,
    spec: &VersionSpec,
    crate_name: &CrateName,
) -> Result<CrateVersion, SourceError> {
    let versions: Vec<Version> = body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<SparseIndexEntry>(line).ok())
        .filter(|entry| !entry.yanked)
        .filter_map(|entry| Version::parse(&entry.vers).ok())
        .collect();

    spec.select(&versions)
        .ok_or_else(|| SourceError::VersionNotFound {
            crate_name: crate_name.clone(),
            spec: spec.clone(),
        })
}

/// Says where to look next for a crate name that the sparse index does not know.
fn not_found_hint(name: &CrateName) -> String {
    let name = name.as_str();
    if matches!(name, "std" | "core" | "alloc" | "proc_macro" | "test") {
        return "; the standard library is not on crates.io, and this server does not serve it"
            .to_owned();
    }
    // A Rust path spells a package's `-` as `_`, but the index knows only the package name.
    let respelled = if name.contains('_') {
        name.replace('_', "-")
    } else {
        name.replace('-', "_")
    };
    if respelled == name {
        String::new()
    } else {
        format!("; crate names on crates.io use `-` or `_`: try `{respelled}`")
    }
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
    fn missing_crate_suggests_the_other_spelling_and_explains_std() {
        let message = |name: &str| {
            SourceError::CrateNotFound {
                crate_name: name.parse().unwrap(),
            }
            .to_string()
        };
        assert_eq!(
            message("tower_http"),
            "crate `tower_http` was not found on crates.io; \
             crate names on crates.io use `-` or `_`: try `tower-http`"
        );
        assert_eq!(
            message("serde-json"),
            "crate `serde-json` was not found on crates.io; \
             crate names on crates.io use `-` or `_`: try `serde_json`"
        );
        assert_eq!(
            message("std"),
            "crate `std` was not found on crates.io; \
             the standard library is not on crates.io, and this server does not serve it"
        );
    }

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
    fn resolves_exact_and_rejects_missing_version() {
        let name: CrateName = "serde".parse().unwrap();
        let ok_spec: VersionSpec = "1.0.219".parse().unwrap();
        assert_eq!(
            resolve_from_index_lines(SAMPLE_INDEX, &ok_spec, &name)
                .unwrap()
                .to_string(),
            "1.0.219"
        );
        let missing: VersionSpec = "9.9.9".parse().unwrap();
        assert!(matches!(
            resolve_from_index_lines(SAMPLE_INDEX, &missing, &name),
            Err(SourceError::VersionNotFound {
                crate_name: _,
                spec: _,
            })
        ));
    }

    #[test]
    fn falls_back_to_prerelease_when_no_stable_exists() {
        let name: CrateName = "demo".parse().unwrap();
        let index = r#"{"vers":"0.1.0-rc.1","yanked":false}"#;
        let resolved = resolve_from_index_lines(index, &VersionSpec::Latest, &name).unwrap();
        assert_eq!(resolved.to_string(), "0.1.0-rc.1");
    }

    #[test]
    fn parses_checksum_from_sparse_index_lines() {
        let name: CrateName = "serde".parse().unwrap();
        let ver = CrateVersion::new("1.0.219".parse().unwrap());
        let expected = "a".repeat(64);
        let index = format!(
            "{{\"vers\":\"1.0.218\",\"cksum\":\"{}\",\"yanked\":false}}\n{{\"vers\":\"1.0.219\",\"cksum\":\"{expected}\",\"yanked\":false}}\n",
            "b".repeat(64)
        );
        assert_eq!(
            parse_checksum_from_index(&index, &name, &ver).unwrap(),
            expected
        );
        let missing = CrateVersion::new("9.9.9".parse().unwrap());
        assert!(parse_checksum_from_index(&index, &name, &missing).is_err());
    }
}
