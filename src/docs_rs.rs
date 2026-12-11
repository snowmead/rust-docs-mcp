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

/// HTTP source backed by the crates.io sparse index and docs.rs rustdoc JSON endpoint.
#[derive(Clone)]
pub struct DocsRsClient {
    client: reqwest::Client,
    index_base: String,
    docs_base: String,
    archive_base: String,
}

impl DocsRsClient {
    /// Creates a client pointing at `index.crates.io` and `docs.rs`.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError::HttpClientInit`] if the TLS/HTTP client cannot be built.
    pub fn new() -> Result<Self, SourceError> {
        Self::with_base_urls(
            INDEX_BASE_URL.to_owned(),
            DOCS_BASE_URL.to_owned(),
            CRATE_ARCHIVE_BASE_URL.to_owned(),
        )
    }

    /// Creates a client with custom base URLs for sparse index, docs.rs, and `.crate` archives.
    ///
    /// # Errors
    ///
    /// Returns [`SourceError::HttpClientInit`] if the TLS/HTTP client cannot be built.
    pub fn with_base_urls(
        index_base: String,
        docs_base: String,
        archive_base: String,
    ) -> Result<Self, SourceError> {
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
            index_base,
            docs_base,
            archive_base,
        })
    }

    /// Returns the `.crate` archive download URL for `(name, version)`.
    pub(crate) fn crate_archive_url(&self, name: &CrateName, version: &CrateVersion) -> String {
        format!("{}/{name}/{name}-{version}.crate", self.archive_base)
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
        let url = format!("{}/{}", self.index_base, name.sparse_index_path());
        let bytes = self
            .get_bytes(url, MAX_INDEX_BYTES, |status| {
                (status == StatusCode::NOT_FOUND).then(|| SourceError::CrateNotFound {
                    crate_name: name.clone(),
                })
            })
            .await?;
        let body = String::from_utf8_lossy(&bytes);
        resolve_from_index_lines(&body, spec, name)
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
        let url = format!("{}/{}", self.index_base, name.sparse_index_path());
        let bytes = self
            .get_bytes(url, MAX_INDEX_BYTES, |status| {
                (status == StatusCode::NOT_FOUND).then(|| SourceError::CrateNotFound {
                    crate_name: name.clone(),
                })
            })
            .await?;
        let body = String::from_utf8_lossy(&bytes);
        parse_checksum_from_index(&body, name, version)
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
        let url = format!("{}/crate/{name}/{version}/json", self.docs_base);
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

    #[tokio::test]
    async fn get_bytes_enforces_response_size_cap() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let responses = [
                "HTTP/1.1 200 OK\r\nContent-Length: 1073741824\r\nConnection: close\r\n\r\nhello"
                    .to_owned(),
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                    "x".repeat(128)
                ),
                "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_owned(),
            ];
            for resp in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = stream.read(&mut req);
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let client = DocsRsClient::new().unwrap();
        // 1. Oversized Content-Length header rejected immediately.
        let err1 = client
            .get_bytes(
                format!("http://{addr}/cl"),
                MAX_RUSTDOC_RESPONSE_BYTES,
                |_| None,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err1,
            SourceError::ResponseTooLarge {
                url: _,
                limit_bytes: MAX_RUSTDOC_RESPONSE_BYTES
            }
        ));

        // 2. Oversized streamed body without Content-Length rejected mid-stream.
        let err2 = client
            .get_bytes(format!("http://{addr}/stream"), 64, |_| None)
            .await
            .unwrap_err();
        assert!(matches!(
            err2,
            SourceError::ResponseTooLarge {
                url: _,
                limit_bytes: 64
            }
        ));

        // 3. Body within cap succeeds.
        let ok = client
            .get_bytes(format!("http://{addr}/ok"), 64, |_| None)
            .await
            .unwrap();
        assert_eq!(ok, b"hello");
        server.join().unwrap();
    }
}
