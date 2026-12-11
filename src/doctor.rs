//! Environment health checks for `rust-docs-mcp doctor`.

use reqwest::Client;
use serde::Serialize;
use std::fmt::Write as _;
use std::future::Future;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
const DOCS_RS_URL: &str = "https://docs.rs";
const CRATES_IO_URL: &str = "https://index.crates.io/config.json";
const GITHUB_RATE_LIMIT_URL: &str = "https://api.github.com/rate_limit";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_FREE_BYTES: u64 = 1024 * 1024 * 1024;

/// Outcome of a single diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    /// Check passed with no issues.
    Pass,
    /// Optional capability is missing or degraded; core docs.rs queries still work.
    Warn,
    /// Required capability failed.
    Fail,
}

/// Result of one named check in a [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckResult {
    /// Stable check name.
    pub name: &'static str,
    /// Pass, warn, or fail status.
    pub status: CheckStatus,
    /// Diagnostic detail.
    pub message: String,
}

/// Full report produced by `rust-docs-mcp doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    /// `true` when no check reported [`CheckStatus::Fail`].
    pub ok: bool,
    /// Worst status across all checks.
    pub status: CheckStatus,
    /// Individual check outcomes.
    pub checks: Vec<CheckResult>,
}

/// Observed state of the cache directory and its filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheDirStatus {
    /// Directory (or nearest existing ancestor) is writable.
    Writable {
        /// Available bytes on the filesystem, when known.
        free_bytes: Option<u64>,
    },
    /// Directory cannot be created or written.
    Unwritable {
        /// Failure reason.
        reason: String,
    },
}

/// Environment probe boundary for deterministic offline tests.
pub trait DoctorProbe {
    /// Sends an HTTP check and returns the status code or error message.
    fn check_url(
        &self,
        url: &str,
        bearer_token: Option<&str>,
    ) -> impl Future<Output = Result<u16, String>> + Send;
    /// Checks cache directory writability and available space.
    fn cache_dir_status(&self, path: &Path) -> CacheDirStatus;
    /// Runs a command and returns its trimmed first stdout line on exit 0.
    fn command_output(&self, program: &str, args: &[&str]) -> Option<String>;
    /// Reads an environment variable if present.
    fn env_var(&self, key: &str) -> Option<String>;
}

/// Live system implementation of [`DoctorProbe`].
pub struct SystemProbe {
    client: Client,
}

impl DoctorReport {
    /// Builds a report from an ordered list of [`CheckResult`] values.
    #[must_use]
    pub fn from_checks(checks: Vec<CheckResult>) -> Self {
        let status = if checks.iter().any(|c| c.status == CheckStatus::Fail) {
            CheckStatus::Fail
        } else if checks.iter().any(|c| c.status == CheckStatus::Warn) {
            CheckStatus::Warn
        } else {
            CheckStatus::Pass
        };
        Self {
            ok: status != CheckStatus::Fail,
            status,
            checks,
        }
    }

    /// Formats the report as plain pass/warn/fail lines with a summary.
    #[must_use]
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        let [mut pass, mut warn, mut fail] = [0usize; 3];
        for c in &self.checks {
            let (tag, count) = match c.status {
                CheckStatus::Pass => ("PASS", &mut pass),
                CheckStatus::Warn => ("WARN", &mut warn),
                CheckStatus::Fail => ("FAIL", &mut fail),
            };
            *count += 1;
            let _ = writeln!(out, "[{tag}] {}: {}", c.name, c.message);
        }
        let verdict = match self.status {
            CheckStatus::Pass => "all checks passed",
            CheckStatus::Warn => "ok with warnings",
            CheckStatus::Fail => "checks failed",
        };
        let _ = write!(
            out,
            "\nSummary: {verdict} ({pass} pass, {warn} warn, {fail} fail)"
        );
        out
    }

    /// Formats the report as pretty-printed JSON.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] if serialization fails.
    pub fn render_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

impl SystemProbe {
    /// Builds a live probe with short connect and request timeouts.
    ///
    /// # Errors
    ///
    /// Returns [`reqwest::Error`] if the HTTP client cannot be initialized.
    pub fn new() -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(PROBE_TIMEOUT)
            .timeout(PROBE_TIMEOUT)
            .build()?;
        Ok(Self { client })
    }
}

impl DoctorProbe for SystemProbe {
    async fn check_url(&self, url: &str, bearer_token: Option<&str>) -> Result<u16, String> {
        let req = match bearer_token {
            Some(token) => self.client.get(url).bearer_auth(token),
            None => self.client.head(url),
        };
        req.send()
            .await
            .map(|r| r.status().as_u16())
            .map_err(|e| e.to_string())
    }

    fn cache_dir_status(&self, path: &Path) -> CacheDirStatus {
        if path.exists() && !path.is_dir() {
            return CacheDirStatus::Unwritable {
                reason: "path exists and is not a directory".to_owned(),
            };
        }
        let Some(dir) = std::iter::successors(Some(path), |p| p.parent()).find(|p| p.is_dir())
        else {
            return CacheDirStatus::Unwritable {
                reason: "no existing parent directory found".to_owned(),
            };
        };
        match tempfile::NamedTempFile::new_in(dir) {
            Ok(_) => CacheDirStatus::Writable {
                free_bytes: available_space_bytes(dir),
            },
            Err(err) => CacheDirStatus::Unwritable {
                reason: err.to_string(),
            },
        }
    }

    fn command_output(&self, program: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(program).args(args).output().ok()?;
        out.status.success().then_some(())?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }

    fn env_var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

/// Runs all diagnostic checks against `cache_dir` using `probe`.
pub async fn run_checks(cache_dir: &Path, probe: &impl DoctorProbe) -> DoctorReport {
    let (docs_rs, crates_io, github_token) = tokio::join!(
        check_endpoint("docs.rs", DOCS_RS_URL, probe),
        check_endpoint("crates.io", CRATES_IO_URL, probe),
        check_github_token(probe),
    );
    DoctorReport::from_checks(vec![
        docs_rs,
        crates_io,
        check_cache_dir(cache_dir, probe),
        check_git(probe),
        check_nightly(probe),
        github_token,
    ])
}

fn item(name: &'static str, status: CheckStatus, message: String) -> CheckResult {
    CheckResult {
        name,
        status,
        message,
    }
}

async fn check_endpoint(name: &'static str, url: &str, probe: &impl DoctorProbe) -> CheckResult {
    let (status, msg) = match probe.check_url(url, None).await {
        Ok(code @ 200..=399) => (CheckStatus::Pass, format!("reachable (HTTP {code})")),
        Ok(code) => (
            CheckStatus::Fail,
            format!("unexpected HTTP {code} from {url}"),
        ),
        Err(err) => (CheckStatus::Fail, format!("unreachable ({url}): {err}")),
    };
    item(name, status, msg)
}

fn check_cache_dir(cache_dir: &Path, probe: &impl DoctorProbe) -> CheckResult {
    let p = cache_dir.display();
    let (status, msg) = match probe.cache_dir_status(cache_dir) {
        CacheDirStatus::Writable {
            free_bytes: Some(b),
        } if b >= MIN_FREE_BYTES => (CheckStatus::Pass, format!("{p} ({} free)", format_bytes(b))),
        CacheDirStatus::Writable {
            free_bytes: Some(b),
        } => (
            CheckStatus::Warn,
            format!(
                "{p} has low free space ({} free; recommend >= 1.0 GiB)",
                format_bytes(b)
            ),
        ),
        CacheDirStatus::Writable { free_bytes: None } => (
            CheckStatus::Warn,
            format!("{p} is writable (free space unavailable)"),
        ),
        CacheDirStatus::Unwritable { reason } => {
            (CheckStatus::Fail, format!("{p} is not writable: {reason}"))
        }
    };
    item("cache", status, msg)
}

fn check_git(probe: &impl DoctorProbe) -> CheckResult {
    let (status, msg) = match probe.command_output("git", &["--version"]) {
        Some(ver) => (CheckStatus::Pass, ver),
        None => (
            CheckStatus::Warn,
            "not found (optional; needed only for git crate sources)".to_owned(),
        ),
    };
    item("git", status, msg)
}

fn check_nightly(probe: &impl DoctorProbe) -> CheckResult {
    let custom = probe
        .env_var("RUST_DOCS_MCP_TOOLCHAIN")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let selector = format!("+{}", custom.as_deref().unwrap_or("nightly"));
    let (status, msg) = match (
        probe.command_output("rustc", &[&selector, "--version"]),
        custom,
    ) {
        (Some(ver), Some(tc)) => (
            CheckStatus::Pass,
            format!("{ver} (via RUST_DOCS_MCP_TOOLCHAIN={tc})"),
        ),
        (Some(ver), None) => (
            CheckStatus::Pass,
            format!("{ver} (optional; used for local builds)"),
        ),
        (None, Some(tc)) => (
            CheckStatus::Warn,
            format!(
                "RUST_DOCS_MCP_TOOLCHAIN={tc} is unavailable (optional; needed only for local builds)"
            ),
        ),
        (None, None) => (
            CheckStatus::Warn,
            "not installed (optional; needed only for local builds)".to_owned(),
        ),
    };
    item("nightly", status, msg)
}

async fn check_github_token(probe: &impl DoctorProbe) -> CheckResult {
    let Some(raw) = probe.env_var("GITHUB_TOKEN") else {
        return item(
            "github_token",
            CheckStatus::Pass,
            "not set (optional)".to_owned(),
        );
    };
    let token = raw.trim();
    if token.is_empty() {
        return item(
            "github_token",
            CheckStatus::Warn,
            "GITHUB_TOKEN is set but empty".to_owned(),
        );
    }
    let (status, msg) = match probe.check_url(GITHUB_RATE_LIMIT_URL, Some(token)).await {
        Ok(200..=299) => (
            CheckStatus::Pass,
            "GITHUB_TOKEN is set and accepted by GitHub API".to_owned(),
        ),
        Ok(code @ (401 | 403)) => (
            CheckStatus::Fail,
            format!("GITHUB_TOKEN rejected by GitHub API (HTTP {code})"),
        ),
        Ok(code) => (
            CheckStatus::Warn,
            format!("GITHUB_TOKEN set; GitHub API returned HTTP {code}"),
        ),
        Err(err) => (
            CheckStatus::Warn,
            format!("GITHUB_TOKEN set; verification failed: {err}"),
        ),
    };
    item("github_token", status, msg)
}

#[cfg(unix)]
fn available_space_bytes(dir: &Path) -> Option<u64> {
    let out = Command::new("df").arg("-kP").arg(dir).output().ok()?;
    out.status.success().then_some(())?;
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .nth(1)?
        .to_owned();
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let pct = tokens.iter().position(|t| t.ends_with('%'))?;
    tokens
        .get(pct.checked_sub(1)?)?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

#[cfg(not(unix))]
fn available_space_bytes(_dir: &Path) -> Option<u64> {
    None
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= MIN_FREE_BYTES {
        format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}
