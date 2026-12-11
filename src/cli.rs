//! Command-line interface for running the MCP server, calling tools,
//! running diagnostics, and updating the prebuilt binary.

use crate::cache::{self, CacheError, DEFAULT_LRU_CAPACITY, DocsCache};
use crate::docs_rs::{DocsRsClient, SourceError};
use crate::doctor::{self, SystemProbe};
use crate::mcp::{self, McpError, McpServer};
use clap::{Parser, Subcommand};
use reqwest::StatusCode;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, ClientJsonRpcMessage, ClientRequest, ContentBlock,
    RequestId, ServerJsonRpcMessage, ServerResult,
};
use rmcp::service::serve_directly;
use rmcp::transport::OneshotTransport;
use semver::Version;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use tempfile::NamedTempFile;
use thiserror::Error;
use tracing_subscriber::EnvFilter;

const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
const REPO_SLUG: &str = "snowmead/rust-docs-mcp";
const RELEASES_ROOT: &str = "https://github.com/snowmead/rust-docs-mcp/releases";
const CHECKSUMS_FILE: &str = "SHA256SUMS.txt";
const UPDATE_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const UPDATE_READ_TIMEOUT: Duration = Duration::from_secs(60);
const UPDATE_TOTAL_TIMEOUT: Duration = Duration::from_secs(300);
const PACKAGE_MANAGED_PREFIXES: &[&str] = &[
    "/nix/store",
    "/opt/homebrew",
    "/usr/local/Cellar",
    "/home/linuxbrew",
    "/snap",
    "/usr/bin",
    "/usr/sbin",
    "/bin",
    "/sbin",
];

/// Errors returned from top-level CLI execution.
#[derive(Debug, Error)]
pub enum CliError {
    /// Cache setup error.
    #[error(transparent)]
    Cache(#[from] CacheError),
    /// Docs.rs HTTP client error.
    #[error(transparent)]
    Source(#[from] SourceError),
    /// JSON parsing or serialization error.
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// `--params` did not decode to a JSON object.
    #[error("--params must be a JSON object")]
    ParamsNotObject,
    /// Tool execution failed.
    #[error("{0}")]
    Tool(String),
    /// MCP server error.
    #[error(transparent)]
    Mcp(#[from] McpError),
    /// HTTP client error during doctor or update.
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// Non-success HTTP status during release download.
    #[error("download `{url}` returned HTTP {status}")]
    HttpStatus {
        /// Request URL.
        url: String,
        /// HTTP status code.
        status: StatusCode,
    },
    /// No prebuilt release binary exists for this platform.
    #[error("no prebuilt release binary is published for {os}/{arch}")]
    UnsupportedPlatform {
        /// Target OS.
        os: &'static str,
        /// Target CPU architecture.
        arch: &'static str,
    },
    /// Checksum manifest omitted the expected asset entry.
    #[error("checksum for `{asset}` not found in {CHECKSUMS_FILE}")]
    MissingChecksum {
        /// Release asset filename.
        asset: String,
    },
    /// Downloaded binary SHA-256 did not match `SHA256SUMS.txt`.
    #[error("checksum mismatch for `{asset}`: expected {expected}, got {actual}")]
    ChecksumMismatch {
        /// Release asset filename.
        asset: String,
        /// Expected SHA-256 hex digest.
        expected: String,
        /// Computed SHA-256 hex digest.
        actual: String,
    },
    /// `gh attestation verify` rejected the downloaded binary.
    #[error("GitHub attestation verification failed for `{asset}`: {detail}")]
    AttestationFailed {
        /// Release asset filename.
        asset: String,
        /// Verification stderr/stdout detail.
        detail: String,
    },
    /// Version tag did not match `vMAJOR.MINOR.PATCH[-PRERELEASE]`.
    #[error("invalid version tag `{tag}`; expected vMAJOR.MINOR.PATCH[-PRERELEASE]")]
    InvalidVersionTag {
        /// Rejected version tag string.
        tag: String,
    },
    /// Release URL used a non-HTTPS scheme.
    #[error("refusing non-HTTPS release URL `{url}`; only https:// is permitted")]
    InsecureReleaseUrl {
        /// Rejected release URL.
        url: String,
    },
    /// Release redirect response did not include a valid tag `Location`.
    #[error("could not resolve release tag from `{url}`")]
    MissingReleaseRedirect {
        /// Request URL whose redirect lacked a tag.
        url: String,
    },
    /// Latest release is older than the installed version and `--force` was not passed.
    #[error(
        "refusing to downgrade from {current} to {target}; pass --force or --version to downgrade"
    )]
    DowngradeRefused {
        /// Currently installed version.
        current: String,
        /// Target release version.
        target: String,
    },
    /// Target binary already exists and `--force` was not passed to `install`.
    #[error("target `{path}` already exists; pass --force to overwrite")]
    TargetExists {
        /// Existing destination path.
        path: PathBuf,
    },
    /// Target path is a symlink or inside a package-managed directory.
    #[error(
        "refusing to overwrite `{path}` ({reason}); upgrade via your package manager or pass a non-symlink --target"
    )]
    PackageManagedTarget {
        /// Refused target path.
        path: PathBuf,
        /// Explanation for why the target was refused.
        reason: String,
    },
    /// Filesystem I/O failure while replacing the binary.
    #[error("I/O error at `{path}`: {source}")]
    Io {
        /// Path involved in the failure.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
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
    /// Invoke any registered MCP tool by name and print its output to stdout.
    Call {
        /// Registered tool name (for example `get_item`, `crate_overview`, `search_items`).
        tool: String,
        /// JSON object of tool arguments.
        #[arg(long, default_value = "{}")]
        params: String,
    },
    /// Check network reachability, cache space, git, optional nightly, and `GITHUB_TOKEN`.
    Doctor {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Download the latest GitHub release binary for this platform, verify its checksum, and replace the binary.
    Update {
        /// Specific release tag to install (defaults to latest).
        #[arg(long)]
        version: Option<String>,
        /// Allow downgrading or reinstalling the current version.
        #[arg(long)]
        force: bool,
        /// Target binary path to replace (defaults to the running executable).
        #[arg(long)]
        target: Option<PathBuf>,
        /// Override the release download base URL.
        #[arg(long, env = "RUST_DOCS_MCP_RELEASE_URL", hide = true)]
        release_url: Option<String>,
    },
    /// Copy the running binary to a target directory (compatibility shim for legacy `update`).
    #[command(hide = true)]
    Install {
        /// Directory to install the binary into (defaults to `~/.local/bin`).
        #[arg(long)]
        target_dir: Option<PathBuf>,
        /// Overwrite an existing binary at the destination.
        #[arg(long)]
        force: bool,
    },
}

/// Executes the parsed CLI command and returns the process exit code.
///
/// # Errors
///
/// Returns [`CliError`] if setup, tool dispatch, release update, or the MCP server fails.
pub async fn run(cli: Cli) -> Result<ExitCode, CliError> {
    init_tracing();
    let cache_dir = match cli.cache_dir {
        Some(dir) => dir,
        None => cache::default_cache_dir()?,
    };
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            mcp::serve_stdio(build_server(cache_dir)?).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Call { tool, params } => {
            println!(
                "{}",
                call_tool(build_server(cache_dir)?, &tool, &params).await?
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Doctor { json } => {
            let report = doctor::run_checks(&cache_dir, &SystemProbe::new()?).await;
            println!(
                "{}",
                if json {
                    report.render_json()?
                } else {
                    report.render_text()
                }
            );
            Ok(if report.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Update {
            version,
            force,
            target,
            release_url,
        } => {
            let path = match target {
                Some(p) => p,
                None => std::env::current_exe().map_err(io_err(Path::new("current_exe")))?,
            };
            match run_update_with_options(
                &UpdateOptions {
                    version: version.as_deref(),
                    release_url: release_url.as_deref(),
                    force,
                    current_version: env!("CARGO_PKG_VERSION"),
                    transport: TransportSecurity::HttpsOnly,
                    timeouts: UpdateTimeouts::default(),
                    attestation: AttestationPolicy::SystemGh,
                },
                &path,
            )
            .await?
            {
                UpdateOutcome::AlreadyUpToDate { version } => {
                    println!("rust-docs-mcp {version} is already up to date");
                }
                UpdateOutcome::Updated {
                    asset,
                    sha256,
                    tag: _,
                    attestation,
                } => {
                    match attestation {
                        AttestationStatus::Verified => {}
                        AttestationStatus::SkippedGhMissing => {
                            eprintln!(
                                "note: gh not installed; verified SHA-256 checksum only (install gh to verify GitHub attestations)"
                            );
                        }
                        AttestationStatus::SkippedGhUnsupported => {
                            eprintln!(
                                "note: gh does not support 'attestation'; verified SHA-256 checksum only (upgrade gh to verify GitHub attestations)"
                            );
                        }
                        AttestationStatus::SkippedGhUnauthenticated => {
                            eprintln!(
                                "note: gh is not authenticated; verified SHA-256 checksum only (run 'gh auth login' to verify GitHub attestations)"
                            );
                        }
                    }
                    println!("Updated {} ({asset}, sha256 {sha256})", path.display());
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Install { target_dir, force } => {
            let dir = match target_dir {
                Some(d) => d,
                None => etcetera::home_dir()
                    .map_err(|err| CliError::Io {
                        path: PathBuf::from("~"),
                        source: std::io::Error::other(err),
                    })?
                    .join(".local")
                    .join("bin"),
            };
            let dest = install_self_to_dir(&dir, force)?;
            println!("Installed {}", dest.display());
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Dispatches any registered tool by name through `server`'s MCP tool router.
///
/// # Errors
///
/// Returns [`CliError`] if `params_json` is invalid, the tool is unknown, or the tool fails.
pub async fn call_tool(
    server: McpServer,
    tool: &str,
    params_json: &str,
) -> Result<String, CliError> {
    let Value::Object(arguments) = serde_json::from_str::<Value>(params_json)? else {
        return Err(CliError::ParamsNotObject);
    };
    let req = CallToolRequestParams::new(tool.replace('-', "_")).with_arguments(arguments);
    let msg = ClientJsonRpcMessage::request(
        ClientRequest::CallToolRequest(CallToolRequest::new(req)),
        RequestId::Number(1),
    );
    let (transport, mut rx) = OneshotTransport::new(msg);
    let running = serve_directly(server, transport, None);
    let mut outcome = None;
    while let Some(reply) = rx.recv().await {
        match reply {
            ServerJsonRpcMessage::Response(res) => {
                outcome = Some(extract_tool_output(res.result));
                break;
            }
            ServerJsonRpcMessage::Error(err) => {
                outcome = Some(Err(CliError::Tool(err.error.message.into_owned())));
                break;
            }
            _ => {}
        }
    }
    let _ = running.waiting().await;
    outcome.unwrap_or_else(|| Err(CliError::Tool("tool call returned no response".to_owned())))
}

/// Returns the release asset filename for `(os, arch)`.
///
/// # Errors
///
/// Returns [`CliError::UnsupportedPlatform`] if no prebuilt binary is published.
pub fn release_asset_for(os: &'static str, arch: &'static str) -> Result<&'static str, CliError> {
    match (os, arch) {
        ("macos", "aarch64") => Ok("rust-docs-mcp-aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("rust-docs-mcp-x86_64-apple-darwin"),
        ("linux", "x86_64") => Ok("rust-docs-mcp-x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Ok("rust-docs-mcp-aarch64-unknown-linux-gnu"),
        ("windows", "x86_64") => Ok("rust-docs-mcp-x86_64-pc-windows-msvc.exe"),
        _ => Err(CliError::UnsupportedPlatform { os, arch }),
    }
}

/// Verifies `bytes` against `asset`'s SHA-256 entry in `checksums_text`.
///
/// # Errors
///
/// Returns [`CliError::MissingChecksum`] or [`CliError::ChecksumMismatch`].
pub fn verify_sha256(checksums_text: &str, asset: &str, bytes: &[u8]) -> Result<String, CliError> {
    let expected = checksums_text
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let (digest, file) = (parts.next()?, parts.next()?);
            let name = file.trim_start_matches('*').trim_start_matches("./");
            (name == asset && digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| digest.to_ascii_lowercase())
        })
        .ok_or_else(|| CliError::MissingChecksum {
            asset: asset.to_owned(),
        })?;
    let actual = sha256_hex(bytes);
    if actual != expected {
        return Err(CliError::ChecksumMismatch {
            asset: asset.to_owned(),
            expected,
            actual,
        });
    }
    Ok(actual)
}

/// Verifies `binary_bytes` against `checksums_text` and atomically replaces `target`.
///
/// # Errors
///
/// Returns [`CliError`] if checksum verification or binary replacement fails.
pub fn install_verified_binary(
    checksums_text: &str,
    asset: &str,
    binary_bytes: &[u8],
    target: &Path,
) -> Result<String, CliError> {
    ensure_updatable_target(target)?;
    let digest = verify_sha256(checksums_text, asset, binary_bytes)?;
    replace_binary_atomic(target, binary_bytes)?;
    Ok(digest)
}

/// Checks that `target` is neither a symlink nor under a package-managed prefix.
///
/// # Errors
///
/// Returns [`CliError::PackageManagedTarget`] if overwriting `target` would
/// replace a symlink or package-managed binary.
pub fn ensure_updatable_target(target: &Path) -> Result<(), CliError> {
    if let Ok(meta) = std::fs::symlink_metadata(target)
        && meta.file_type().is_symlink()
    {
        let resolved = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        return Err(CliError::PackageManagedTarget {
            path: target.to_path_buf(),
            reason: format!("target is a symlink to `{}`", resolved.display()),
        });
    }
    if is_package_managed_path(target) {
        return Err(CliError::PackageManagedTarget {
            path: target.to_path_buf(),
            reason: "path is under a package-managed directory".to_owned(),
        });
    }
    if let Ok(canonical) = std::fs::canonicalize(target)
        && is_package_managed_path(&canonical)
    {
        return Err(CliError::PackageManagedTarget {
            path: target.to_path_buf(),
            reason: format!("resolves to package-managed path `{}`", canonical.display()),
        });
    }
    Ok(())
}

fn is_package_managed_path(path: &Path) -> bool {
    PACKAGE_MANAGED_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(Path::new(prefix)))
}

/// Validates a release tag against `^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$`.
///
/// # Errors
///
/// Returns [`CliError::InvalidVersionTag`] if `tag` does not match.
pub fn validate_release_tag(tag: &str) -> Result<(), CliError> {
    let invalid = || CliError::InvalidVersionTag {
        tag: tag.to_owned(),
    };
    let rest = tag.strip_prefix('v').ok_or_else(invalid)?;
    let (core, prerelease) = match rest.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (rest, None),
    };
    let mut parts = core.split('.');
    let valid_part =
        |p: Option<&str>| p.is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    if !(valid_part(parts.next())
        && valid_part(parts.next())
        && valid_part(parts.next())
        && parts.next().is_none())
    {
        return Err(invalid());
    }
    if let Some(pre) = prerelease
        && (pre.is_empty()
            || !pre
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'))
    {
        return Err(invalid());
    }
    Ok(())
}

/// Transport security policy for release downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportSecurity {
    /// Enforce HTTPS for both initial URLs and redirects.
    HttpsOnly,
    /// Permit plain HTTP against local test servers.
    AllowInsecureHttpForTests,
}

/// HTTP timeouts applied to release update downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateTimeouts {
    /// TCP/TLS connection establishment timeout.
    pub connect: Duration,
    /// Idle read timeout between received body chunks.
    pub read: Duration,
    /// Total end-to-end request timeout.
    pub total: Duration,
}

impl Default for UpdateTimeouts {
    fn default() -> Self {
        Self {
            connect: UPDATE_CONNECT_TIMEOUT,
            read: UPDATE_READ_TIMEOUT,
            total: UPDATE_TOTAL_TIMEOUT,
        }
    }
}

/// How release updates run GitHub build-provenance attestation verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttestationPolicy {
    /// Run `gh attestation verify` when `gh` is on `PATH`; otherwise fall back to SHA-256.
    SystemGh,
    /// Run an explicit `gh` binary path (used in tests).
    ExplicitGh(PathBuf),
    /// Skip `gh` invocation as if `gh` were not installed.
    SkipMissingGh,
}

/// Result of GitHub attestation verification during an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttestationStatus {
    /// Verified via `gh attestation verify`.
    Verified,
    /// `gh` was not installed; fell back to SHA-256 verification only.
    SkippedGhMissing,
    /// Installed `gh` does not support the `attestation` command; fell back to SHA-256 only.
    SkippedGhUnsupported,
    /// `gh` is not authenticated (`gh auth status` failed); fell back to SHA-256 only.
    SkippedGhUnauthenticated,
}

/// Options controlling [`run_update_with_options`].
#[derive(Debug, Clone)]
pub struct UpdateOptions<'a> {
    /// Specific release tag to install (`None` resolves latest).
    pub version: Option<&'a str>,
    /// Override the release download base URL.
    pub release_url: Option<&'a str>,
    /// Allow downgrades and reinstalling the current version.
    pub force: bool,
    /// Installed crate version to compare against.
    pub current_version: &'a str,
    /// Transport security policy.
    pub transport: TransportSecurity,
    /// Network timeouts for slow or stalled connections.
    pub timeouts: UpdateTimeouts,
    /// Attestation verification policy.
    pub attestation: AttestationPolicy,
}

/// Outcome of [`run_update_with_options`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// Target release matches the installed version; no download or write occurred.
    AlreadyUpToDate {
        /// Installed version string.
        version: String,
    },
    /// Downloaded, verified, and replaced the target binary.
    Updated {
        /// Release asset filename.
        asset: &'static str,
        /// Verified SHA-256 hex digest.
        sha256: String,
        /// Resolved release tag, when known.
        tag: Option<String>,
        /// Outcome of GitHub build provenance verification.
        attestation: AttestationStatus,
    },
}

/// Downloads and verifies a release binary and replaces `target`.
///
/// # Errors
///
/// Returns [`CliError`] if validation, version checks, download, verification,
/// or replacement fails.
pub async fn run_update_with_options(
    options: &UpdateOptions<'_>,
    target: &Path,
) -> Result<UpdateOutcome, CliError> {
    if let Some(tag) = options.version {
        validate_release_tag(tag)?;
    }
    ensure_updatable_target(target)?;
    if options.transport == TransportSecurity::HttpsOnly
        && let Some(url) = options.release_url
        && !url.starts_with("https://")
    {
        return Err(CliError::InsecureReleaseUrl {
            url: url.to_owned(),
        });
    }
    let asset = release_asset_for(std::env::consts::OS, std::env::consts::ARCH)?;
    let https_only = options.transport == TransportSecurity::HttpsOnly;
    let no_redirect_client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .https_only(https_only)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(options.timeouts.connect)
        .read_timeout(options.timeouts.read)
        .timeout(options.timeouts.total)
        .build()?;
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .https_only(https_only)
        .connect_timeout(options.timeouts.connect)
        .read_timeout(options.timeouts.read)
        .timeout(options.timeouts.total)
        .build()?;
    let (base, resolved_tag) =
        resolve_release_base(&no_redirect_client, options.release_url, options.version).await?;

    if let Some(tag) = resolved_tag.as_deref()
        && let (Ok(current), Ok(target_ver)) = (
            Version::parse(options.current_version),
            Version::parse(tag.trim_start_matches('v')),
        )
    {
        if target_ver == current && !options.force {
            return Ok(UpdateOutcome::AlreadyUpToDate {
                version: current.to_string(),
            });
        }
        if target_ver < current && !options.force && options.version.is_none() {
            return Err(CliError::DowngradeRefused {
                current: current.to_string(),
                target: target_ver.to_string(),
            });
        }
    }

    let sums = fetch_bytes(&client, &format!("{base}/{CHECKSUMS_FILE}")).await?;
    let binary = fetch_bytes(&client, &format!("{base}/{asset}")).await?;
    let sha256 = verify_sha256(&String::from_utf8_lossy(&sums), asset, &binary)?;
    let attestation = verify_binary_attestation(asset, &binary, &options.attestation)?;
    replace_binary_atomic(target, &binary)?;
    Ok(UpdateOutcome::Updated {
        asset,
        sha256,
        tag: resolved_tag,
        attestation,
    })
}

fn verify_binary_attestation(
    asset: &str,
    bytes: &[u8],
    policy: &AttestationPolicy,
) -> Result<AttestationStatus, CliError> {
    let gh_program: &Path = match policy {
        AttestationPolicy::SystemGh => Path::new("gh"),
        AttestationPolicy::ExplicitGh(path) => path.as_path(),
        AttestationPolicy::SkipMissingGh => return Ok(AttestationStatus::SkippedGhMissing),
    };
    let help_out = match std::process::Command::new(gh_program)
        .args(["attestation", "--help"])
        .output()
    {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AttestationStatus::SkippedGhMissing);
        }
        Err(err) => return Err(io_err(gh_program)(err)),
    };
    if !help_out.status.success() {
        return Ok(AttestationStatus::SkippedGhUnsupported);
    }
    let auth_out = match std::process::Command::new(gh_program)
        .args(["auth", "status"])
        .output()
    {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AttestationStatus::SkippedGhMissing);
        }
        Err(err) => return Err(io_err(gh_program)(err)),
    };
    if !auth_out.status.success() {
        return Ok(AttestationStatus::SkippedGhUnauthenticated);
    }

    let mut tmp = NamedTempFile::new().map_err(io_err(Path::new("attestation_temp")))?;
    let tmp_path = tmp.path().to_path_buf();
    tmp.write_all(bytes).map_err(io_err(&tmp_path))?;
    tmp.as_file().sync_all().map_err(io_err(&tmp_path))?;

    let output = std::process::Command::new(gh_program)
        .args(["attestation", "verify"])
        .arg(&tmp_path)
        .args(["--repo", REPO_SLUG])
        .output()
        .map_err(io_err(gh_program))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("exited with {}", output.status)
        } else {
            stderr
        };
        return Err(CliError::AttestationFailed {
            asset: asset.to_owned(),
            detail,
        });
    }
    Ok(AttestationStatus::Verified)
}

async fn resolve_release_base(
    no_redirect_client: &reqwest::Client,
    release_url: Option<&str>,
    version: Option<&str>,
) -> Result<(String, Option<String>), CliError> {
    let root = match release_url {
        None => RELEASES_ROOT,
        Some(url) => {
            let trimmed = url.trim_end_matches('/');
            if trimmed.ends_with("/releases") {
                trimmed
            } else if let Some(prefix) = trimmed.strip_suffix("/latest")
                && prefix.ends_with("/releases")
            {
                prefix
            } else {
                return Ok((trimmed.to_owned(), version.map(str::to_owned)));
            }
        }
    };
    let tag = match version {
        Some(tag) => tag.to_owned(),
        None => resolve_latest_tag(no_redirect_client, &format!("{root}/latest")).await?,
    };
    Ok((format!("{root}/download/{tag}"), Some(tag)))
}

async fn resolve_latest_tag(
    no_redirect_client: &reqwest::Client,
    latest_url: &str,
) -> Result<String, CliError> {
    let resp = no_redirect_client.get(latest_url).send().await?;
    let status = resp.status();
    if !status.is_redirection() {
        return Err(CliError::HttpStatus {
            url: latest_url.to_owned(),
            status,
        });
    }
    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| CliError::MissingReleaseRedirect {
            url: latest_url.to_owned(),
        })?;
    let path_only = location
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let tag = path_only
        .rsplit_once("/tag/")
        .map(|(_, t)| t)
        .ok_or_else(|| CliError::MissingReleaseRedirect {
            url: latest_url.to_owned(),
        })?;
    validate_release_tag(tag)?;
    Ok(tag.to_owned())
}

async fn fetch_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, CliError> {
    let resp = client.get(url).send().await?;
    let (status, final_url) = (resp.status(), resp.url().to_string());
    if !status.is_success() {
        return Err(CliError::HttpStatus {
            url: final_url,
            status,
        });
    }
    Ok(resp.bytes().await?.to_vec())
}

/// Copies the currently running executable into `target_dir`.
///
/// # Errors
///
/// Returns [`CliError::TargetExists`] when the destination already exists and
/// `force` is `false`, or [`CliError::Io`] on filesystem failure.
pub fn install_self_to_dir(target_dir: &Path, force: bool) -> Result<PathBuf, CliError> {
    let bin_name = if cfg!(windows) {
        "rust-docs-mcp.exe"
    } else {
        "rust-docs-mcp"
    };
    let dest = target_dir.join(bin_name);
    if dest.exists() && !force {
        return Err(CliError::TargetExists { path: dest });
    }
    std::fs::create_dir_all(target_dir).map_err(io_err(target_dir))?;
    let current = std::env::current_exe().map_err(io_err(Path::new("current_exe")))?;
    let bytes = std::fs::read(&current).map_err(io_err(&current))?;
    replace_binary_atomic(&dest, &bytes)?;
    Ok(dest)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn replace_binary_atomic(target: &Path, bytes: &[u8]) -> Result<(), CliError> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = NamedTempFile::new_in(parent).map_err(io_err(parent))?;
    let tmp_path = tmp.path().to_path_buf();
    tmp.write_all(bytes).map_err(io_err(&tmp_path))?;
    tmp.as_file().sync_all().map_err(io_err(&tmp_path))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = match std::fs::metadata(target) {
            Ok(meta) => meta.permissions().mode() | 0o100,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0o755,
            Err(err) => return Err(io_err(target)(err)),
        };
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(mode))
            .map_err(io_err(&tmp_path))?;
    }
    #[cfg(windows)]
    let backup = target
        .exists()
        .then(|| {
            let backup = target.with_extension("exe.old");
            let _ = std::fs::remove_file(&backup);
            std::fs::rename(target, &backup)
                .map_err(io_err(target))
                .map(|()| backup)
        })
        .transpose()?;
    if let Err(err) = tmp.persist(target) {
        #[cfg(windows)]
        if let Some(backup) = backup {
            let _ = std::fs::rename(&backup, target);
        }
        return Err(io_err(target)(err.error));
    }
    #[cfg(windows)]
    if let Some(backup) = backup {
        let _ = std::fs::remove_file(backup);
    }
    Ok(())
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> CliError + '_ {
    move |source| CliError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn build_server(cache_dir: PathBuf) -> Result<McpServer, CliError> {
    Ok(McpServer::new(
        DocsCache::new(cache_dir, DEFAULT_LRU_CAPACITY),
        DocsRsClient::new()?,
    ))
}

fn extract_tool_output(result: ServerResult) -> Result<String, CliError> {
    let ServerResult::CallToolResult(call_result) = result else {
        return Err(CliError::Tool(
            "unexpected MCP response for tool call".to_owned(),
        ));
    };
    let mut text = call_result
        .content
        .iter()
        .filter_map(ContentBlock::as_text)
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty()
        && let Some(structured) = call_result.structured_content
    {
        text = serde_json::to_string_pretty(&structured)?;
    }
    if call_result.is_error == Some(true) {
        return Err(CliError::Tool(text));
    }
    Ok(text)
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}
