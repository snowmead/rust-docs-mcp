//! Offline tests for CLI `call` dispatch, `doctor --json`, `update` checksum
//! verification, and `install.sh` allow-list rewriting and `--dry-run`.

use clap::Parser as _;
use rust_docs_mcp::cache::{DEFAULT_LRU_CAPACITY, DocsCache, write_atomic};
use rust_docs_mcp::cli::{self, Cli, CliError, Command as CliCommand};
use rust_docs_mcp::doctor::{self, CacheDirStatus, CheckStatus, DoctorProbe};
use rust_docs_mcp::domain::{CrateName, CrateVersion};
use rust_docs_mcp::rustdoc;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

const SEMVER_V61: &[u8] = include_bytes!("fixtures/semver-1.0.28-v61.json.zst");

const OLD_TOOLS: &[&str] = &[
    "mcp__rust-docs__cache_crate",
    "mcp__rust-docs__remove_crate",
    "mcp__rust-docs__list_cached_crates",
    "mcp__rust-docs__list_crate_versions",
    "mcp__rust-docs__get_crates_metadata",
    "mcp__rust-docs__cache_operations",
    "mcp__rust-docs__list_crate_items",
    "mcp__rust-docs__search_items",
    "mcp__rust-docs__search_items_preview",
    "mcp__rust-docs__get_item_details",
    "mcp__rust-docs__get_item_docs",
    "mcp__rust-docs__get_item_source",
    "mcp__rust-docs__get_dependencies",
    "mcp__rust-docs__structure",
    "mcp__rust-docs__search_items_fuzzy",
];

const REMOVED_OLD_TOOLS: &[&str] = &[
    "mcp__rust-docs__list_cached_crates",
    "mcp__rust-docs__list_crate_versions",
    "mcp__rust-docs__get_crates_metadata",
    "mcp__rust-docs__cache_operations",
    "mcp__rust-docs__list_crate_items",
    "mcp__rust-docs__search_items_preview",
    "mcp__rust-docs__get_item_details",
    "mcp__rust-docs__get_item_docs",
    "mcp__rust-docs__get_item_source",
    "mcp__rust-docs__get_dependencies",
    "mcp__rust-docs__structure",
    "mcp__rust-docs__search_items_fuzzy",
];

const NEW_TOOLS: &[&str] = &[
    "mcp__rust-docs__search_items",
    "mcp__rust-docs__get_item",
    "mcp__rust-docs__crate_overview",
    "mcp__rust-docs__cache_status",
    "mcp__rust-docs__cache_crate",
    "mcp__rust-docs__remove_crate",
];

fn seed_semver_fixture(cache_root: &Path) {
    let cache = DocsCache::new(cache_root.to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name: CrateName = "semver".parse().unwrap();
    let version = CrateVersion::new("1.0.28".parse().unwrap());
    let json_bytes = rustdoc::decode_bytes(SEMVER_V61).unwrap();
    write_atomic(&cache.crate_json_path(&name, &version), &json_bytes).unwrap();
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn install_sh_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("install.sh")
}

struct StubProbe {
    urls: HashMap<String, Result<u16, String>>,
    expected_bearer: Option<String>,
    cache_status: CacheDirStatus,
    commands: HashMap<(String, Vec<String>), String>,
    env: HashMap<String, String>,
}

impl DoctorProbe for StubProbe {
    async fn check_url(&self, url: &str, bearer_token: Option<&str>) -> Result<u16, String> {
        if url.contains("api.github.com") {
            assert_eq!(bearer_token, self.expected_bearer.as_deref());
        }
        self.urls
            .get(url)
            .cloned()
            .unwrap_or_else(|| Err(format!("unstubbed url: {url}")))
    }

    fn cache_dir_status(&self, _path: &Path) -> CacheDirStatus {
        self.cache_status.clone()
    }

    fn command_output(&self, program: &str, args: &[&str]) -> Option<String> {
        let key = (
            program.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect(),
        );
        self.commands.get(&key).cloned()
    }

    fn env_var(&self, key: &str) -> Option<String> {
        self.env.get(key).cloned()
    }
}

fn base_healthy_probe() -> StubProbe {
    let mut urls = HashMap::new();
    urls.insert("https://docs.rs".to_owned(), Ok(200));
    urls.insert("https://index.crates.io/config.json".to_owned(), Ok(200));

    let mut commands = HashMap::new();
    commands.insert(
        ("git".to_owned(), vec!["--version".to_owned()]),
        "git version 2.47.0".to_owned(),
    );
    commands.insert(
        (
            "rustc".to_owned(),
            vec!["+nightly".to_owned(), "--version".to_owned()],
        ),
        "rustc 1.102.0-nightly (2026-12-01)".to_owned(),
    );

    StubProbe {
        urls,
        expected_bearer: None,
        cache_status: CacheDirStatus::Writable {
            free_bytes: Some(8 * 1024 * 1024 * 1024),
        },
        commands,
        env: HashMap::new(),
    }
}

#[test]
fn cli_call_dispatches_registered_tools_by_name_and_exits_nonzero_on_error() {
    let cache_dir = TempDir::new().unwrap();
    seed_semver_fixture(cache_dir.path());
    let bin = env!("CARGO_BIN_EXE_rust-docs-mcp");

    // 1. Dispatch `get_item` by exact name.
    let get_item = Command::new(bin)
        .args(["--cache-dir"])
        .arg(cache_dir.path())
        .args([
            "call",
            "get_item",
            "--params",
            r#"{"crate":"semver","version":"1.0.28","path":"semver::Version","include":["signature"]}"#,
        ])
        .output()
        .unwrap();
    assert!(
        get_item.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&get_item.stderr)
    );
    let get_item_stdout = String::from_utf8(get_item.stdout).unwrap();
    assert!(get_item_stdout.contains("pub struct Version"));

    // 2. Dispatch `crate_overview` dynamically through the same tool router (no CLI enum).
    let overview = Command::new(bin)
        .args(["--cache-dir"])
        .arg(cache_dir.path())
        .args([
            "call",
            "crate_overview",
            "--params",
            r#"{"crate":"semver","version":"1.0.28","sections":["structure"]}"#,
        ])
        .output()
        .unwrap();
    assert!(
        overview.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&overview.stderr)
    );
    let overview_stdout = String::from_utf8(overview.stdout).unwrap();
    assert!(
        overview_stdout.contains("semver 1.0.28"),
        "got:\n{overview_stdout}"
    );
    assert!(
        overview_stdout.contains("Version"),
        "got:\n{overview_stdout}"
    );

    // 3. Hyphenated tool names normalize to underscore names.
    let hyphen = Command::new(bin)
        .args(["--cache-dir"])
        .arg(cache_dir.path())
        .args([
            "call",
            "crate-overview",
            "--params",
            r#"{"crate":"semver","version":"1.0.28","sections":["structure"]}"#,
        ])
        .output()
        .unwrap();
    assert!(hyphen.status.success());

    // 4. Tool error (missing item) exits non-zero.
    let missing_item = Command::new(bin)
        .args(["--cache-dir"])
        .arg(cache_dir.path())
        .args([
            "call",
            "get_item",
            "--params",
            r#"{"crate":"semver","version":"1.0.28","path":"semver::NoSuchItem"}"#,
        ])
        .output()
        .unwrap();
    assert!(!missing_item.status.success());
    let missing_stderr = String::from_utf8_lossy(&missing_item.stderr);
    assert!(
        missing_stderr.contains("not found"),
        "stderr: {missing_stderr}"
    );

    // 5. Unknown tool name exits non-zero.
    let unknown_tool = Command::new(bin)
        .args(["--cache-dir"])
        .arg(cache_dir.path())
        .args(["call", "totally_unknown_tool", "--params", "{}"])
        .output()
        .unwrap();
    assert!(!unknown_tool.status.success());

    // 6. Non-object JSON in `--params` exits non-zero.
    let bad_params = Command::new(bin)
        .args(["--cache-dir"])
        .arg(cache_dir.path())
        .args(["call", "get_item", "--params", "[]"])
        .output()
        .unwrap();
    assert!(!bad_params.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad_params.stderr);
    assert!(bad_stderr.contains("JSON object"), "stderr: {bad_stderr}");
}

#[tokio::test]
async fn doctor_json_reports_pass_warn_and_fail_with_stubbed_checks() {
    // Verify CLI flag parsing for `doctor --json`.
    let parsed = Cli::try_parse_from(["rust-docs-mcp", "doctor", "--json"]).unwrap();
    assert!(matches!(
        parsed.command,
        Some(CliCommand::Doctor { json: true })
    ));

    let cache_path = Path::new("/tmp/fake-rdm-cache");

    // 1. All checks pass (including valid GITHUB_TOKEN).
    let mut pass_probe = base_healthy_probe();
    pass_probe
        .env
        .insert("GITHUB_TOKEN".to_owned(), "ghp_valid_token".to_owned());
    pass_probe.expected_bearer = Some("ghp_valid_token".to_owned());
    pass_probe
        .urls
        .insert("https://api.github.com/rate_limit".to_owned(), Ok(200));

    let pass_report = doctor::run_checks(cache_path, &pass_probe).await;
    let pass_json: Value = serde_json::from_str(&pass_report.render_json().unwrap()).unwrap();
    assert_eq!(pass_json["ok"], true);
    assert_eq!(pass_json["status"], "pass");
    let checks = pass_json["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 6);
    for check in checks {
        assert_eq!(check["status"], "pass", "expected pass for {check}");
    }

    // 2. Optional capabilities missing or low disk space => `ok: true`, `status: "warn"`.
    let mut warn_probe = base_healthy_probe();
    warn_probe.commands.clear();
    warn_probe.cache_status = CacheDirStatus::Writable {
        free_bytes: Some(256 * 1024 * 1024),
    };
    let warn_report = doctor::run_checks(cache_path, &warn_probe).await;
    let warn_json: Value = serde_json::from_str(&warn_report.render_json().unwrap()).unwrap();
    assert_eq!(warn_json["ok"], true);
    assert_eq!(warn_json["status"], "warn");
    let status_of = |report: &Value, name: &str| {
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()["status"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(status_of(&warn_json, "docs.rs"), "pass");
    assert_eq!(status_of(&warn_json, "crates.io"), "pass");
    assert_eq!(status_of(&warn_json, "cache"), "warn");
    assert_eq!(status_of(&warn_json, "git"), "warn");
    assert_eq!(status_of(&warn_json, "nightly"), "warn");
    assert_eq!(status_of(&warn_json, "github_token"), "pass");
    let warn_text = warn_report.render_text();
    assert!(warn_text.contains("[PASS] docs.rs:"));
    assert!(warn_text.contains("[WARN] nightly:"));

    // 3. Required check failures => `ok: false`, `status: "fail"`.
    let mut fail_probe = base_healthy_probe();
    fail_probe
        .urls
        .insert("https://docs.rs".to_owned(), Err("dns failed".to_owned()));
    fail_probe.cache_status = CacheDirStatus::Unwritable {
        reason: "permission denied".to_owned(),
    };
    fail_probe
        .env
        .insert("GITHUB_TOKEN".to_owned(), "ghp_bad".to_owned());
    fail_probe.expected_bearer = Some("ghp_bad".to_owned());
    fail_probe
        .urls
        .insert("https://api.github.com/rate_limit".to_owned(), Ok(401));

    let fail_report = doctor::run_checks(cache_path, &fail_probe).await;
    assert_eq!(fail_report.status, CheckStatus::Fail);
    let fail_json: Value = serde_json::from_str(&fail_report.render_json().unwrap()).unwrap();
    assert_eq!(fail_json["ok"], false);
    assert_eq!(fail_json["status"], "fail");
    assert_eq!(status_of(&fail_json, "docs.rs"), "fail");
    assert_eq!(status_of(&fail_json, "cache"), "fail");
    assert_eq!(status_of(&fail_json, "github_token"), "fail");
    assert!(fail_report.render_text().contains("[FAIL] docs.rs:"));
}

#[test]
fn update_verifies_checksum_and_refuses_mismatch() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("rust-docs-mcp");
    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();

    fs::write(&target, b"old-binary").unwrap();

    // 1. Valid checksum installs cleanly.
    let v1_bytes = b"#!/bin/sh\necho v1\n";
    let v1_sum = sha256_hex(v1_bytes);
    let sums = format!("{v1_sum}  {asset}\n");
    let verified = cli::install_verified_binary(&sums, asset, v1_bytes, &target).unwrap();
    assert_eq!(verified, v1_sum);
    assert_eq!(fs::read(&target).unwrap(), v1_bytes);

    // 2. Checksum mismatch is refused and preserves the existing binary untouched.
    let tampered = b"#!/bin/sh\necho tampered\n";
    let err = cli::install_verified_binary(&sums, asset, tampered, &target).unwrap_err();
    assert!(
        matches!(
            err,
            CliError::ChecksumMismatch {
                asset: _,
                expected: _,
                actual: _,
            }
        ),
        "expected ChecksumMismatch, got {err:?}"
    );
    assert_eq!(fs::read(&target).unwrap(), v1_bytes);

    // 3. Missing entry in SHA256SUMS.txt is refused and preserves existing binary.
    let err = cli::install_verified_binary(
        "0000000000000000000000000000000000000000000000000000000000000000  other-asset\n",
        asset,
        tampered,
        &target,
    )
    .unwrap_err();
    assert!(
        matches!(err, CliError::MissingChecksum { asset: _ }),
        "expected MissingChecksum, got {err:?}"
    );
    assert_eq!(fs::read(&target).unwrap(), v1_bytes);
}

#[cfg(unix)]
#[test]
fn install_sh_rewrites_allow_list_verifies_checksum_and_supports_dry_run() {
    use std::os::unix::fs::PermissionsExt as _;

    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let tmp = TempDir::new().unwrap();
    let release_dir = tmp.path().join("release");
    let install_dir = tmp.path().join("bin");
    let settings_path = tmp.path().join("settings.json");
    fs::create_dir_all(&release_dir).unwrap();

    let payload = b"#!/bin/sh\necho rust-docs-mcp-fixture\n";
    let payload_sum = sha256_hex(payload);
    fs::write(release_dir.join(asset), payload).unwrap();
    fs::write(
        release_dir.join("SHA256SUMS.txt"),
        format!("{payload_sum}  {asset}\n"),
    )
    .unwrap();

    let mut initial_allow: Vec<Value> = vec![json!("Read"), json!("Bash(cargo test)")];
    initial_allow.extend(OLD_TOOLS.iter().map(|t| json!(t)));
    initial_allow.push(json!("mcp__other__inspect"));

    let initial_settings = json!({
        "model": "claude-opus-4-6",
        "env": { "RUST_LOG": "info" },
        "permissions": {
            "allow": initial_allow,
            "deny": ["Bash(rm -rf /)"]
        }
    });
    let initial_raw = serde_json::to_string_pretty(&initial_settings).unwrap();
    fs::write(&settings_path, &initial_raw).unwrap();

    let release_url = format!("file://{}", release_dir.display());

    // 1. `--dry-run` shows planned binary + allow-list changes and leaves disk untouched.
    let dry = install_sh_base_cmd(tmp.path(), &[])
        .args(["--dry-run", "--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&settings_path)
        .args(["--release-url", &release_url])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_out = String::from_utf8(dry.stdout).unwrap();
    assert!(dry_out.contains("[DRY-RUN]"), "stdout:\n{dry_out}");
    assert!(dry_out.contains(asset), "stdout:\n{dry_out}");
    assert!(
        dry_out.contains("- mcp__rust-docs__structure"),
        "stdout:\n{dry_out}"
    );
    assert!(
        dry_out.contains("+ mcp__rust-docs__get_item"),
        "stdout:\n{dry_out}"
    );
    assert!(
        dry_out.contains("+ mcp__rust-docs__crate_overview"),
        "stdout:\n{dry_out}"
    );
    assert!(
        dry_out.contains("+ mcp__rust-docs__cache_status"),
        "stdout:\n{dry_out}"
    );
    assert!(!install_dir.join("rust-docs-mcp").exists());
    assert_eq!(fs::read_to_string(&settings_path).unwrap(), initial_raw);

    // 2. Real install downloads, verifies checksum, installs binary, and rewrites allow list.
    let run = install_sh_base_cmd(tmp.path(), &[])
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&settings_path)
        .args(["--release-url", &release_url])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "install.sh failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let run_out = String::from_utf8(run.stdout).unwrap();
    assert!(
        !run_out.contains("file://"),
        "file:// fetch must not print stray URLs to stdout:\n{run_out}"
    );
    assert!(
        run_out.contains("Changed: installed rust-docs-mcp"),
        "stdout:\n{run_out}"
    );
    assert!(
        run_out.contains("removed 12, added 3, kept 3 other"),
        "stdout:\n{run_out}"
    );

    let installed_bin = install_dir.join("rust-docs-mcp");
    assert_eq!(fs::read(&installed_bin).unwrap(), payload);
    let mode = fs::metadata(&installed_bin).unwrap().permissions().mode();
    assert_ne!(mode & 0o111, 0, "installed binary must be executable");

    let updated: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(updated["model"], "claude-opus-4-6");
    assert_eq!(updated["env"]["RUST_LOG"], "info");
    assert_eq!(updated["permissions"]["deny"], json!(["Bash(rm -rf /)"]));

    let allow: Vec<&str> = updated["permissions"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for old in REMOVED_OLD_TOOLS {
        assert!(
            !allow.contains(old),
            "old tool `{old}` should have been removed"
        );
    }
    for new in NEW_TOOLS {
        assert_eq!(
            allow.iter().filter(|entry| *entry == new).count(),
            1,
            "new tool `{new}` should appear exactly once"
        );
    }
    let non_rdm: Vec<&str> = allow
        .iter()
        .copied()
        .filter(|entry| !entry.starts_with("mcp__rust-docs__"))
        .collect();
    assert_eq!(
        non_rdm,
        &["Read", "Bash(cargo test)", "mcp__other__inspect"],
        "unrelated entries must be kept in order"
    );

    // 3. Re-running is idempotent and reports no allow-list changes.
    let second = install_sh_base_cmd(tmp.path(), &[])
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&settings_path)
        .args(["--release-url", &release_url])
        .output()
        .unwrap();
    assert!(second.status.success());
    let second_out = String::from_utf8(second.stdout).unwrap();
    assert!(
        second_out.contains("already up to date"),
        "stdout:\n{second_out}"
    );
}

#[cfg(unix)]
#[test]
fn install_sh_refuses_checksum_mismatch_without_installing() {
    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let tmp = TempDir::new().unwrap();
    let release_dir = tmp.path().join("bad-release");
    let install_dir = tmp.path().join("bin");
    let settings_path = tmp.path().join("settings.json");
    fs::create_dir_all(&release_dir).unwrap();

    fs::write(release_dir.join(asset), b"tampered-binary").unwrap();
    fs::write(
        release_dir.join("SHA256SUMS.txt"),
        format!("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff  {asset}\n"),
    )
    .unwrap();
    fs::write(&settings_path, r#"{"permissions":{"allow":["Read"]}}"#).unwrap();

    let output = Command::new("bash")
        .arg(install_sh_path())
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&settings_path)
        .args([
            "--release-url",
            &format!("file://{}", release_dir.display()),
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "checksum mismatch must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Checksum mismatch"),
        "stderr should explain checksum mismatch: {stderr}"
    );
    assert!(
        !install_dir.join("rust-docs-mcp").exists(),
        "binary must not be installed when checksum fails"
    );
}

#[cfg(unix)]
#[test]
fn install_sh_checksum_lookup_avoids_interval_regex() {
    let script = fs::read_to_string(install_sh_path()).unwrap();
    assert!(
        !script.contains("{64}"),
        "install.sh must not use {{64}} interval regex (breaks mawk 1.3.4)"
    );

    let tmp = TempDir::new().unwrap();
    let sums = tmp.path().join("SHA256SUMS.txt");
    let valid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let upper = "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789";
    let short = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde";
    let long = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0";
    let bad_hex = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz";
    fs::write(
        &sums,
        format!(
            "{valid}  rust-docs-mcp-linux\n\
             {upper}  *./rust-docs-mcp-darwin\n\
             {short}  short-asset\n\
             {long}  long-asset\n\
             {bad_hex}  bad-hex-asset\n"
        ),
    )
    .unwrap();

    let lookup = |asset: &str| {
        let out = Command::new("bash")
            .args([
                "-c",
                r#"eval "$(sed -n '/^lookup_expected_sha256()/,/^}/p' "$1")"; lookup_expected_sha256 "$2" "$3""#,
                "--",
            ])
            .arg(install_sh_path())
            .arg(&sums)
            .arg(asset)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };

    assert_eq!(lookup("rust-docs-mcp-linux"), valid);
    assert_eq!(lookup("rust-docs-mcp-darwin"), upper.to_ascii_lowercase());
    assert_eq!(lookup("short-asset"), "");
    assert_eq!(lookup("long-asset"), "");
    assert_eq!(lookup("bad-hex-asset"), "");
}

#[cfg(unix)]
#[test]
fn install_sh_migrates_only_existing_allow_list_entries() {
    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let tmp = TempDir::new().unwrap();
    let release_dir = tmp.path().join("release");
    let install_dir = tmp.path().join("bin");
    fs::create_dir_all(&release_dir).unwrap();

    let payload = b"#!/bin/sh\necho rust-docs-mcp-fixture\n";
    let sum = sha256_hex(payload);
    fs::write(release_dir.join(asset), payload).unwrap();
    fs::write(
        release_dir.join("SHA256SUMS.txt"),
        format!("{sum}  {asset}\n"),
    )
    .unwrap();
    let release_url = format!("file://{}", release_dir.display());

    // 1. No prior rust-docs entries: leave settings untouched and print suggested list.
    let no_prior = tmp.path().join("no-prior.json");
    let no_prior_raw = r#"{"permissions":{"allow":["Read","Bash(cargo test)"]}}"#;
    fs::write(&no_prior, no_prior_raw).unwrap();
    let out = install_sh_base_cmd(tmp.path(), &[])
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&no_prior)
        .args(["--release-url", &release_url])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("Suggested Claude Code permissions.allow"),
        "stdout:\n{stdout}"
    );
    assert_eq!(fs::read_to_string(&no_prior).unwrap(), no_prior_raw);

    // 2. Single old entry maps to single new entry; never adds remove_crate or unrelated tools.
    let single = tmp.path().join("single.json");
    fs::write(
        &single,
        r#"{"permissions":{"allow":["Read","mcp__rust-docs__get_item_docs"]}}"#,
    )
    .unwrap();
    let out = install_sh_base_cmd(tmp.path(), &[])
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&single)
        .args(["--release-url", &release_url])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let updated: Value = serde_json::from_str(&fs::read_to_string(&single).unwrap()).unwrap();
    assert_eq!(
        updated["permissions"]["allow"],
        json!(["Read", "mcp__rust-docs__get_item"])
    );

    // 3. Old entries without remove_crate never add remove_crate.
    let no_remove = tmp.path().join("no-remove.json");
    let old_without_remove: Vec<&str> = OLD_TOOLS
        .iter()
        .copied()
        .filter(|t| *t != "mcp__rust-docs__remove_crate")
        .collect();
    fs::write(
        &no_remove,
        serde_json::to_string_pretty(&json!({"permissions": {"allow": old_without_remove}}))
            .unwrap(),
    )
    .unwrap();
    let out = install_sh_base_cmd(tmp.path(), &[])
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&no_remove)
        .args(["--release-url", &release_url])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let updated: Value = serde_json::from_str(&fs::read_to_string(&no_remove).unwrap()).unwrap();
    let allow: Vec<&str> = updated["permissions"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(!allow.contains(&"mcp__rust-docs__remove_crate"));
    assert!(allow.contains(&"mcp__rust-docs__get_item"));
    assert!(allow.contains(&"mcp__rust-docs__crate_overview"));
    assert!(allow.contains(&"mcp__rust-docs__cache_status"));
    assert!(allow.contains(&"mcp__rust-docs__search_items"));
    assert!(allow.contains(&"mcp__rust-docs__cache_crate"));
}

#[cfg(unix)]
fn install_sh_base_cmd(tmp: &Path, extra_excluded: &[&str]) -> Command {
    let mut excluded: Vec<&str> = vec!["claude", "gh"];
    excluded.extend_from_slice(extra_excluded);
    let filtered = path_without_bins(tmp, &excluded);
    let mut cmd = Command::new("bash");
    cmd.arg(install_sh_path())
        .env("PATH", filtered)
        .stdin(Stdio::null());
    cmd
}

#[cfg(unix)]
fn path_without_bins(tmp: &Path, excluded: &[&str]) -> String {
    use std::os::unix::fs::symlink;

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let mut dirs = Vec::new();
    for (idx, dir) in std::env::split_paths(&orig_path).enumerate() {
        let has_excluded = excluded.iter().any(|name| dir.join(name).exists());
        if !has_excluded {
            dirs.push(dir);
            continue;
        }
        let filtered = tmp.join(format!("path-filter-{idx}"));
        fs::create_dir_all(&filtered).unwrap();
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if excluded.iter().any(|ex| name == *ex) {
                    continue;
                }
                let _ = symlink(entry.path(), filtered.join(name));
            }
        }
        dirs.push(filtered);
    }
    std::env::join_paths(dirs)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

#[cfg(unix)]
#[test]
fn install_sh_settings_preserves_symlink_mode_backup_non_ascii_and_readonly() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let tmp = TempDir::new().unwrap();
    let release_dir = tmp.path().join("release");
    fs::create_dir_all(&release_dir).unwrap();
    let payload = b"#!/bin/sh\necho rust-docs-mcp-fixture\n";
    let sum = sha256_hex(payload);
    fs::write(release_dir.join(asset), payload).unwrap();
    fs::write(
        release_dir.join("SHA256SUMS.txt"),
        format!("{sum}  {asset}\n"),
    )
    .unwrap();
    let release_url = format!("file://{}", release_dir.display());

    let no_py_path = path_without_bins(tmp.path(), &["python3", "claude", "gh"]);
    let py_path = path_without_bins(tmp.path(), &["claude", "gh"]);
    let modes: &[(&str, &str)] = &[("python3", &py_path), ("jq", &no_py_path)];

    for (label, custom_path) in modes {
        let case_dir = tmp.path().join(label);
        let install_dir = case_dir.join("bin");
        let real_dir = case_dir.join("real");
        let link_dir = case_dir.join("link");
        fs::create_dir_all(&real_dir).unwrap();
        fs::create_dir_all(&link_dir).unwrap();

        let real_settings = real_dir.join("settings.json");
        let link_settings = link_dir.join("settings.json");
        let orig_content = "{\n  \"note\": \"café 🦀\",\n  \"permissions\": {\n    \"allow\": [\"Read\", \"mcp__rust-docs__get_item_docs\"]\n  }\n}\n";
        fs::write(&real_settings, orig_content).unwrap();
        fs::set_permissions(&real_settings, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&real_settings, &link_settings).unwrap();

        let out = Command::new("bash")
            .arg(install_sh_path())
            .env("PATH", custom_path)
            .args(["--install-dir"])
            .arg(&install_dir)
            .args(["--claude-settings"])
            .arg(&link_settings)
            .args(["--release-url", &release_url])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "[{label}] install.sh failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Symlink itself is preserved.
        assert!(
            fs::symlink_metadata(&link_settings)
                .unwrap()
                .file_type()
                .is_symlink(),
            "[{label}] symlink was replaced with a regular file"
        );
        // Real target was updated, kept 0600 mode, and preserved non-ASCII literally.
        let updated_raw = fs::read_to_string(&real_settings).unwrap();
        assert!(
            updated_raw.contains("café 🦀"),
            "[{label}] non-ASCII was escaped or lost:\n{updated_raw}"
        );
        let updated_json: Value = serde_json::from_str(&updated_raw).unwrap();
        assert_eq!(
            updated_json["permissions"]["allow"],
            json!(["Read", "mcp__rust-docs__get_item"])
        );
        let mode = fs::metadata(&real_settings).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "[{label}] mode 0600 must be preserved");

        // Backup exists next to real target with original content and 0600 mode.
        let bak_path = real_dir.join("settings.json.bak");
        assert_eq!(
            fs::read_to_string(&bak_path).unwrap(),
            orig_content,
            "[{label}] backup content mismatch"
        );
        let bak_mode = fs::metadata(&bak_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            bak_mode, 0o600,
            "[{label}] backup mode 0600 must be preserved"
        );

        // Read-only target is skipped cleanly and prints suggested/migrated entries.
        let ro_dir = case_dir.join("readonly");
        fs::create_dir_all(&ro_dir).unwrap();
        let ro_settings = ro_dir.join("settings.json");
        fs::write(&ro_settings, orig_content).unwrap();
        fs::set_permissions(&ro_settings, fs::Permissions::from_mode(0o444)).unwrap();

        let ro_out = Command::new("bash")
            .arg(install_sh_path())
            .env("PATH", custom_path)
            .args(["--install-dir"])
            .arg(&install_dir)
            .args(["--claude-settings"])
            .arg(&ro_settings)
            .args(["--release-url", &release_url])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        fs::set_permissions(&ro_settings, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            ro_out.status.success(),
            "[{label}] read-only target should not fail: {}",
            String::from_utf8_lossy(&ro_out.stderr)
        );
        let ro_stdout = String::from_utf8(ro_out.stdout).unwrap();
        assert!(
            ro_stdout.contains("mcp__rust-docs__get_item"),
            "[{label}] should print migrated entry:\n{ro_stdout}"
        );
        assert_eq!(fs::read_to_string(&ro_settings).unwrap(), orig_content);
    }
}

#[cfg(unix)]
#[test]
fn install_sh_warns_on_invalid_json_or_jsonc_and_probes_python3() {
    use std::os::unix::fs::PermissionsExt as _;

    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let tmp = TempDir::new().unwrap();
    let release_dir = tmp.path().join("release");
    let install_dir = tmp.path().join("bin");
    fs::create_dir_all(&release_dir).unwrap();
    let payload = b"#!/bin/sh\necho rust-docs-mcp-fixture\n";
    let sum = sha256_hex(payload);
    fs::write(release_dir.join(asset), payload).unwrap();
    fs::write(
        release_dir.join("SHA256SUMS.txt"),
        format!("{sum}  {asset}\n"),
    )
    .unwrap();
    let release_url = format!("file://{}", release_dir.display());

    // Failing python3 stub (like macOS Xcode CLT stub) must fall back to jq.
    let stub_bin = tmp.path().join("stub-bin");
    fs::create_dir_all(&stub_bin).unwrap();
    let fake_py = stub_bin.join("python3");
    fs::write(&fake_py, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();
    let py_path = path_without_bins(tmp.path(), &["claude", "gh"]);
    let stub_path = format!("{}:{}", stub_bin.display(), py_path);

    let cases: &[(&str, &str)] = &[
        ("invalid-json", "{not valid json"),
        (
            "jsonc",
            "// comment\n{\"permissions\":{\"allow\":[\"mcp__rust-docs__structure\",]}}\n",
        ),
    ];
    for (branch, custom_path) in [("python3", &py_path), ("jq-via-stub-python3", &stub_path)] {
        for (name, content) in cases {
            let settings = tmp.path().join(format!("{branch}-{name}.json"));
            fs::write(&settings, content).unwrap();
            let out = Command::new("bash")
                .arg(install_sh_path())
                .env("PATH", custom_path)
                .args(["--install-dir"])
                .arg(&install_dir)
                .args(["--claude-settings"])
                .arg(&settings)
                .args(["--release-url", &release_url])
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "[{branch}/{name}] expected warn+continue, got stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("[WARN]"),
                "[{branch}/{name}] stderr: {stderr}"
            );
            assert_eq!(fs::read_to_string(&settings).unwrap(), *content);
        }
    }

    // Valid settings still migrate via jq when python3 is a failing stub.
    let valid = tmp.path().join("valid-with-stub-py.json");
    fs::write(
        &valid,
        r#"{"permissions":{"allow":["mcp__rust-docs__structure"]}}"#,
    )
    .unwrap();
    let out = Command::new("bash")
        .arg(install_sh_path())
        .env("PATH", &stub_path)
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&valid)
        .args(["--release-url", &release_url])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_str(&fs::read_to_string(&valid).unwrap()).unwrap();
    assert_eq!(
        parsed["permissions"]["allow"],
        json!(["mcp__rust-docs__crate_overview"])
    );
}

#[cfg(unix)]
#[test]
fn install_sh_jq_dry_run_prints_only_diff_never_whole_file() {
    let tmp = TempDir::new().unwrap();
    let install_dir = tmp.path().join("bin");
    let settings = tmp.path().join("settings.json");
    let secret = "sk-ant-super-secret-value-do-not-print";
    fs::write(
        &settings,
        serde_json::to_string_pretty(&json!({
            "env": { "ANTHROPIC_API_KEY": secret },
            "permissions": {
                "allow": ["Read", "mcp__rust-docs__structure"]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let no_py_path = path_without_bins(tmp.path(), &["python3"]);
    let out = Command::new("bash")
        .arg(install_sh_path())
        .env("PATH", &no_py_path)
        .args(["--dry-run", "--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&settings)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("- mcp__rust-docs__structure"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("+ mcp__rust-docs__crate_overview"),
        "stdout:\n{stdout}"
    );
    assert!(
        !stdout.contains(secret) && !stdout.contains("ANTHROPIC_API_KEY"),
        "jq --dry-run must never print unrelated settings content:\n{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn install_sh_jq_leaves_empty_settings_file_untouched() {
    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let tmp = TempDir::new().unwrap();
    let release_dir = tmp.path().join("release");
    let install_dir = tmp.path().join("bin");
    fs::create_dir_all(&release_dir).unwrap();
    let payload = b"#!/bin/sh\necho rust-docs-mcp-fixture\n";
    let sum = sha256_hex(payload);
    fs::write(release_dir.join(asset), payload).unwrap();
    fs::write(
        release_dir.join("SHA256SUMS.txt"),
        format!("{sum}  {asset}\n"),
    )
    .unwrap();
    let release_url = format!("file://{}", release_dir.display());

    let no_py_path = path_without_bins(tmp.path(), &["python3", "claude", "gh"]);
    for (name, content) in [("empty", ""), ("whitespace", "   \n\t\n")] {
        let settings = tmp.path().join(format!("{name}.json"));
        fs::write(&settings, content).unwrap();
        let out = Command::new("bash")
            .arg(install_sh_path())
            .env("PATH", &no_py_path)
            .args(["--install-dir"])
            .arg(&install_dir)
            .args(["--claude-settings"])
            .arg(&settings)
            .args(["--release-url", &release_url])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "[{name}] stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("empty"),
            "[{name}] expected empty warning, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(fs::read_to_string(&settings).unwrap(), content);
        assert!(!tmp.path().join(format!("{name}.json.bak")).exists());
    }
}

#[cfg(unix)]
#[test]
fn install_sh_uses_mktemp_for_staging_and_cleans_up_on_failure() {
    let script = fs::read_to_string(install_sh_path()).unwrap();
    assert!(
        !script.contains(".tmp.$$"),
        "install.sh must use mktemp rather than predictable .tmp.$$ staging names"
    );

    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let tmp = TempDir::new().unwrap();
    let release_dir = tmp.path().join("release");
    let install_dir = tmp.path().join("bin");
    let shim_dir = tmp.path().join("shim");
    fs::create_dir_all(&release_dir).unwrap();
    fs::create_dir_all(&install_dir).unwrap();
    fs::create_dir_all(&shim_dir).unwrap();

    // Failing chmod shim forces failure right after mktemp + cp create the staging file.
    use std::os::unix::fs::PermissionsExt as _;
    let fake_chmod = shim_dir.join("chmod");
    fs::write(&fake_chmod, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&fake_chmod, fs::Permissions::from_mode(0o755)).unwrap();
    let shim_path = format!(
        "{}:{}",
        shim_dir.display(),
        path_without_bins(tmp.path(), &["claude", "gh"])
    );

    let payload = b"#!/bin/sh\necho ok\n";
    let sum = sha256_hex(payload);
    fs::write(release_dir.join(asset), payload).unwrap();
    fs::write(
        release_dir.join("SHA256SUMS.txt"),
        format!("{sum}  {asset}\n"),
    )
    .unwrap();

    let out = Command::new("bash")
        .arg(install_sh_path())
        .env("PATH", &shim_path)
        .args(["--install-dir"])
        .arg(&install_dir)
        .args([
            "--release-url",
            &format!("file://{}", release_dir.display()),
        ])
        .args(["--claude-settings"])
        .arg(tmp.path().join("missing.json"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "install should fail when chmod fails"
    );

    let leftover: Vec<_> = fs::read_dir(&install_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".rust-docs-mcp."))
        .collect();
    assert!(
        leftover.is_empty(),
        "staging files must be cleaned up on exit, found: {leftover:?}"
    );
}

#[cfg(unix)]
#[test]
fn install_sh_resolves_relative_install_dir_to_absolute_path() {
    let tmp = TempDir::new().unwrap();
    let canonical_tmp = fs::canonicalize(tmp.path()).unwrap();
    let out = Command::new("bash")
        .arg(install_sh_path())
        .current_dir(tmp.path())
        .args(["--dry-run", "--install-dir", "./sub/../rel-bin"])
        .args(["--claude-settings"])
        .arg(tmp.path().join("missing.json"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let expected = canonical_tmp.join("rel-bin/rust-docs-mcp");
    assert!(
        stdout.contains(&expected.display().to_string()),
        "expected absolute install path {} in stdout:\n{stdout}",
        expected.display()
    );
}

#[test]
fn version_tag_validation_accepts_semver_tags_and_rejects_invalid_strings() {
    for valid in ["v0.1.0", "v1.2.3", "v10.20.30-rc.1", "v1.0.0-alpha-1.2"] {
        assert!(
            cli::validate_release_tag(valid).is_ok(),
            "{valid} should be valid"
        );
    }
    for invalid in [
        "",
        "1.0.0",
        "v1.0",
        "v1.0.0.0",
        "v1.0.0-",
        "v1.0.0+meta",
        "../v1.0.0",
        "v1.0.0/../../etc",
        "v1.0.0;id",
    ] {
        assert!(
            matches!(
                cli::validate_release_tag(invalid),
                Err(CliError::InvalidVersionTag { tag: _ })
            ),
            "{invalid} should be rejected"
        );
    }

    // CLI binary rejects invalid --version before touching network.
    let bin = env!("CARGO_BIN_EXE_rust-docs-mcp");
    let out = Command::new(bin)
        .args(["update", "--version", "../evil"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid version tag"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    #[cfg(unix)]
    {
        for invalid in ["1.0.0", "../evil", "v1.0", "v1.0.0;id", "v1.0.0-"] {
            let out = Command::new("bash")
                .arg(install_sh_path())
                .args(["--dry-run", "--version", invalid])
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                !out.status.success(),
                "install.sh must reject invalid version {invalid}"
            );
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("Invalid version tag"),
                "stderr for {invalid}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

#[tokio::test]
async fn release_downloads_refuse_http_urls_by_default() {
    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("rust-docs-mcp");

    let err = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: None,
            release_url: Some("http://127.0.0.1:1/releases"),
            force: false,
            current_version: env!("CARGO_PKG_VERSION"),
            transport: cli::TransportSecurity::HttpsOnly,
            timeouts: cli::UpdateTimeouts::default(),
            attestation: cli::AttestationPolicy::SkipMissingGh,
        },
        &target,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, CliError::InsecureReleaseUrl { url: _ }),
        "expected InsecureReleaseUrl, got {err:?}"
    );

    let bin = env!("CARGO_BIN_EXE_rust-docs-mcp");
    let out = Command::new(bin)
        .args([
            "update",
            "--release-url",
            "http://example.com/releases",
            "--target",
        ])
        .arg(&target)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("non-HTTPS"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    #[cfg(unix)]
    {
        let script = fs::read_to_string(install_sh_path()).unwrap();
        assert!(script.contains("=https") && script.contains("--tlsv1.2"));
        for url in ["http://example.com/releases", "http://127.0.0.1:1/releases"] {
            let out = Command::new("bash")
                .arg(install_sh_path())
                .args(["--dry-run", "--release-url", url])
                .env_remove("RUST_DOCS_MCP_ALLOW_INSECURE_TEST_HTTP")
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(!out.status.success(), "install.sh must refuse {url}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("non-HTTPS"),
                "stderr for {url}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

#[derive(Clone)]
enum MockHttpResponse {
    Ok(Vec<u8>),
    Redirect(String),
    Status(u16),
    Truncated { declared_len: usize, body: Vec<u8> },
}

struct LocalHttpServer {
    base_url: String,
    requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LocalHttpServer {
    fn start(routes: HashMap<String, MockHttpResponse>) -> Self {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::net::TcpListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_clone = Arc::clone(&requests);
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&shutdown);

        let handle = std::thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                        let mut reader = BufReader::new(&stream);
                        let mut request_line = String::new();
                        if reader.read_line(&mut request_line).is_err() {
                            continue;
                        }
                        let mut header_line = String::new();
                        loop {
                            header_line.clear();
                            match reader.read_line(&mut header_line) {
                                Ok(0) | Err(_) => break,
                                Ok(_) if header_line == "\r\n" || header_line == "\n" => break,
                                Ok(_) => {}
                            }
                        }
                        let path = request_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("/")
                            .to_owned();
                        reqs_clone.lock().unwrap().push(path.clone());
                        let resp = routes
                            .get(&path)
                            .cloned()
                            .unwrap_or(MockHttpResponse::Status(404));
                        match resp {
                            MockHttpResponse::Ok(body) => {
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(head.as_bytes());
                                let _ = stream.write_all(&body);
                            }
                            MockHttpResponse::Redirect(loc) => {
                                let head = format!(
                                    "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                );
                                let _ = stream.write_all(head.as_bytes());
                            }
                            MockHttpResponse::Status(code) => {
                                let head = format!(
                                    "HTTP/1.1 {code} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                );
                                let _ = stream.write_all(head.as_bytes());
                            }
                            MockHttpResponse::Truncated { declared_len, body } => {
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {declared_len}\r\nConnection: close\r\n\r\n"
                                );
                                let _ = stream.write_all(head.as_bytes());
                                let _ = stream.write_all(&body);
                            }
                        }
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for LocalHttpServer {
    fn drop(&mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[tokio::test]
async fn release_download_resolves_tag_once_and_handles_redirects_and_http_errors() {
    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let payload = b"#!/bin/sh\necho v2.0.0\n".to_vec();
    let sum = sha256_hex(&payload);
    let sums_body = format!("{sum}  {asset}\n").into_bytes();

    // 1. Happy path: /releases/latest 302s to /releases/tag/v2.0.0?utm=1, and both downloads
    //    302 to query-string CDN URLs.
    let mut routes = HashMap::new();
    routes.insert(
        "/releases/latest".to_owned(),
        MockHttpResponse::Redirect("/releases/tag/v2.0.0?utm=1".to_owned()),
    );
    routes.insert(
        "/releases/download/v2.0.0/SHA256SUMS.txt".to_owned(),
        MockHttpResponse::Redirect("/cdn/blob-sums?sig=abc123".to_owned()),
    );
    routes.insert(
        format!("/releases/download/v2.0.0/{asset}"),
        MockHttpResponse::Redirect("/cdn/blob-bin?sig=xyz789".to_owned()),
    );
    routes.insert(
        "/cdn/blob-sums?sig=abc123".to_owned(),
        MockHttpResponse::Ok(sums_body.clone()),
    );
    routes.insert(
        "/cdn/blob-bin?sig=xyz789".to_owned(),
        MockHttpResponse::Ok(payload.clone()),
    );
    let server = LocalHttpServer::start(routes);
    let releases_url = format!("{}/releases", server.base_url);

    let tmp = TempDir::new().unwrap();
    let cli_target = tmp.path().join("cli-bin");
    let outcome = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: None,
            release_url: Some(&releases_url),
            force: false,
            current_version: env!("CARGO_PKG_VERSION"),
            transport: cli::TransportSecurity::AllowInsecureHttpForTests,
            timeouts: cli::UpdateTimeouts::default(),
            attestation: cli::AttestationPolicy::SkipMissingGh,
        },
        &cli_target,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        cli::UpdateOutcome::Updated {
            asset,
            sha256: sum.clone(),
            tag: Some("v2.0.0".to_owned()),
            attestation: cli::AttestationStatus::SkippedGhMissing,
        }
    );
    assert_eq!(fs::read(&cli_target).unwrap(), payload);

    let reqs = server.requests();
    assert_eq!(
        reqs.iter()
            .filter(|r| r.as_str() == "/releases/latest")
            .count(),
        1
    );
    assert!(reqs.contains(&"/releases/download/v2.0.0/SHA256SUMS.txt".to_owned()));
    assert!(reqs.contains(&format!("/releases/download/v2.0.0/{asset}")));

    #[cfg(unix)]
    {
        let sh_dir = tmp.path().join("sh-bin");
        let out = install_sh_base_cmd(tmp.path(), &[])
            .env("RUST_DOCS_MCP_ALLOW_INSECURE_TEST_HTTP", "1")
            .args(["--install-dir"])
            .arg(&sh_dir)
            .args(["--release-url", &releases_url])
            .args(["--claude-settings"])
            .arg(tmp.path().join("missing.json"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "install.sh failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(fs::read(sh_dir.join("rust-docs-mcp")).unwrap(), payload);
    }

    // 2. HTTP 404, HTTP 500, and truncated body all fail cleanly for both CLI and install.sh.
    let mut err_routes = HashMap::new();
    err_routes.insert(
        "/err500/SHA256SUMS.txt".to_owned(),
        MockHttpResponse::Status(500),
    );
    err_routes.insert(
        "/trunc/SHA256SUMS.txt".to_owned(),
        MockHttpResponse::Ok(sums_body),
    );
    err_routes.insert(
        format!("/trunc/{asset}"),
        MockHttpResponse::Truncated {
            declared_len: 1024,
            body: b"short".to_vec(),
        },
    );
    let err_server = LocalHttpServer::start(err_routes);

    for (path, label) in [
        ("/missing", "404"),
        ("/err500", "500"),
        ("/trunc", "truncated"),
    ] {
        let url = format!("{}{path}", err_server.base_url);
        let target = tmp.path().join(format!("err-{label}"));
        let res = cli::run_update_with_options(
            &cli::UpdateOptions {
                version: None,
                release_url: Some(&url),
                force: false,
                current_version: env!("CARGO_PKG_VERSION"),
                transport: cli::TransportSecurity::AllowInsecureHttpForTests,
                timeouts: cli::UpdateTimeouts::default(),
                attestation: cli::AttestationPolicy::SkipMissingGh,
            },
            &target,
        )
        .await;
        assert!(res.is_err(), "CLI update should fail on {label}");
        assert!(
            !target.exists(),
            "CLI target must not be written on {label}"
        );

        #[cfg(unix)]
        if label != "404" {
            let sh_dir = tmp.path().join(format!("sh-err-{label}"));
            let out = Command::new("bash")
                .arg(install_sh_path())
                .env("RUST_DOCS_MCP_ALLOW_INSECURE_TEST_HTTP", "1")
                .args(["--install-dir"])
                .arg(&sh_dir)
                .args(["--release-url", &url])
                .args(["--claude-settings"])
                .arg(tmp.path().join("missing.json"))
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(!out.status.success(), "install.sh must fail on {label}");
            assert!(!sh_dir.join("rust-docs-mcp").exists());
        }
    }
}

#[tokio::test]
async fn update_checks_semver_noop_on_same_and_refuses_downgrade_without_force() {
    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let payload = b"#!/bin/sh\necho old-bin\n".to_vec();
    let sum = sha256_hex(&payload);
    let sums_body = format!("{sum}  {asset}\n").into_bytes();

    let mut routes = HashMap::new();
    routes.insert(
        "/same/releases/latest".to_owned(),
        MockHttpResponse::Redirect("/same/releases/tag/v1.5.0".to_owned()),
    );
    routes.insert(
        "/older/releases/latest".to_owned(),
        MockHttpResponse::Redirect("/older/releases/tag/v1.4.0".to_owned()),
    );
    routes.insert(
        "/older/releases/download/v1.4.0/SHA256SUMS.txt".to_owned(),
        MockHttpResponse::Ok(sums_body),
    );
    routes.insert(
        format!("/older/releases/download/v1.4.0/{asset}"),
        MockHttpResponse::Ok(payload.clone()),
    );
    let server = LocalHttpServer::start(routes);

    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("rust-docs-mcp");
    fs::write(&target, b"existing-1.5.0").unwrap();

    // 1. Same version is a no-op (never fetches checksums or binary, target untouched).
    let same_url = format!("{}/same/releases", server.base_url);
    let outcome = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: None,
            release_url: Some(&same_url),
            force: false,
            current_version: "1.5.0",
            transport: cli::TransportSecurity::AllowInsecureHttpForTests,
            timeouts: cli::UpdateTimeouts::default(),
            attestation: cli::AttestationPolicy::SkipMissingGh,
        },
        &target,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        cli::UpdateOutcome::AlreadyUpToDate {
            version: "1.5.0".to_owned()
        }
    );
    assert_eq!(fs::read(&target).unwrap(), b"existing-1.5.0");

    // 2. Older version is refused when neither --force nor explicit --version is given.
    let older_url = format!("{}/older/releases", server.base_url);
    let err = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: None,
            release_url: Some(&older_url),
            force: false,
            current_version: "1.5.0",
            transport: cli::TransportSecurity::AllowInsecureHttpForTests,
            timeouts: cli::UpdateTimeouts::default(),
            attestation: cli::AttestationPolicy::SkipMissingGh,
        },
        &target,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            err,
            CliError::DowngradeRefused {
                current: _,
                target: _
            }
        ),
        "expected DowngradeRefused, got {err:?}"
    );
    assert_eq!(fs::read(&target).unwrap(), b"existing-1.5.0");

    // 3. Explicit --version allows installing an older tag.
    let explicit = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: Some("v1.4.0"),
            release_url: Some(&older_url),
            force: false,
            current_version: "1.5.0",
            transport: cli::TransportSecurity::AllowInsecureHttpForTests,
            timeouts: cli::UpdateTimeouts::default(),
            attestation: cli::AttestationPolicy::SkipMissingGh,
        },
        &target,
    )
    .await
    .unwrap();
    assert_eq!(
        explicit,
        cli::UpdateOutcome::Updated {
            asset,
            sha256: sum.clone(),
            tag: Some("v1.4.0".to_owned()),
            attestation: cli::AttestationStatus::SkippedGhMissing,
        }
    );
    assert_eq!(fs::read(&target).unwrap(), payload);

    // 4. --force also allows downgrading from /latest.
    fs::write(&target, b"existing-1.5.0").unwrap();
    let forced = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: None,
            release_url: Some(&older_url),
            force: true,
            current_version: "1.5.0",
            transport: cli::TransportSecurity::AllowInsecureHttpForTests,
            timeouts: cli::UpdateTimeouts::default(),
            attestation: cli::AttestationPolicy::SkipMissingGh,
        },
        &target,
    )
    .await
    .unwrap();
    assert_eq!(
        forced,
        cli::UpdateOutcome::Updated {
            asset,
            sha256: sum,
            tag: Some("v1.4.0".to_owned()),
            attestation: cli::AttestationStatus::SkippedGhMissing,
        }
    );
    assert_eq!(fs::read(&target).unwrap(), payload);
}

#[cfg(unix)]
#[test]
fn install_sh_cargo_fallback_passes_tag_and_errors_on_404_explicit_version() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = TempDir::new().unwrap();
    let stub_bin = tmp.path().join("stub-bin");
    fs::create_dir_all(&stub_bin).unwrap();
    let cargo_log = tmp.path().join("cargo-args.log");

    // Stubbed cargo records arguments and creates <root>/bin/rust-docs-mcp.
    let fake_cargo = stub_bin.join("cargo");
    fs::write(
        &fake_cargo,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> \"{}\"\n\
             root=\"\"\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = \"--root\" ]; then root=\"$2\"; shift 2; continue; fi\n\
               shift\n\
             done\n\
             mkdir -p \"$root/bin\"\n\
             printf '#!/bin/sh\\necho built-from-cargo\\n' > \"$root/bin/rust-docs-mcp\"\n\
             chmod 0755 \"$root/bin/rust-docs-mcp\"\n",
            cargo_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let shim_path = format!(
        "{}:{}",
        stub_bin.display(),
        path_without_bins(tmp.path(), &["claude", "gh"])
    );

    // Server: v2.0.0 exists (SHA256SUMS.txt 200) without this platform's asset (404);
    // v9.9.9 does not exist at all (SHA256SUMS.txt 404).
    let mut routes = HashMap::new();
    routes.insert(
        "/releases/download/v2.0.0/SHA256SUMS.txt".to_owned(),
        MockHttpResponse::Ok(
            b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  other-platform\n"
                .to_vec(),
        ),
    );
    let server = LocalHttpServer::start(routes);
    let releases_url = format!("{}/releases", server.base_url);

    // 1. Explicit version 404 is an error and must NOT invoke cargo.
    let bad_dir = tmp.path().join("bad-bin");
    let bad = Command::new("bash")
        .arg(install_sh_path())
        .env("PATH", &shim_path)
        .env("RUST_DOCS_MCP_ALLOW_INSECURE_TEST_HTTP", "1")
        .args(["--version", "v9.9.9", "--install-dir"])
        .arg(&bad_dir)
        .args(["--release-url", &releases_url])
        .args(["--claude-settings"])
        .arg(tmp.path().join("missing.json"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!bad.status.success(), "explicit 404 version must fail");
    assert!(!cargo_log.exists(), "cargo must not run when release 404s");

    // 2. Existing release with missing platform asset falls back to cargo with `--tag v2.0.0`.
    let ok_dir = tmp.path().join("ok-bin");
    let ok = Command::new("bash")
        .arg(install_sh_path())
        .env("PATH", &shim_path)
        .env("RUST_DOCS_MCP_ALLOW_INSECURE_TEST_HTTP", "1")
        .args(["--version", "v2.0.0", "--install-dir"])
        .arg(&ok_dir)
        .args(["--release-url", &releases_url])
        .args(["--claude-settings"])
        .arg(tmp.path().join("missing.json"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "fallback should succeed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    let logged = fs::read_to_string(&cargo_log).unwrap();
    assert!(
        logged.contains("--tag v2.0.0"),
        "expected --tag v2.0.0 in cargo invocation: {logged}"
    );
    assert!(ok_dir.join("rust-docs-mcp").exists());
}

#[test]
fn hidden_install_subcommand_supports_legacy_updater() {
    let bin = env!("CARGO_BIN_EXE_rust-docs-mcp");
    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_text = String::from_utf8(help.stdout).unwrap();
    assert!(
        !help_text.contains("\n  install"),
        "install subcommand must stay hidden from --help:\n{help_text}"
    );

    let tmp = TempDir::new().unwrap();
    let target_dir = tmp.path().join("legacy-bin");
    let dest = target_dir.join(if cfg!(windows) {
        "rust-docs-mcp.exe"
    } else {
        "rust-docs-mcp"
    });

    // First install copies binary into target_dir.
    let first = Command::new(bin)
        .args(["install", "--target-dir"])
        .arg(&target_dir)
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(dest.exists());
    let ver = Command::new(&dest).arg("--version").output().unwrap();
    assert!(ver.status.success());

    // Without --force, existing binary is preserved and command exits non-zero.
    // Unlink first so Linux does not return ETXTBSY when writing to the just-executed inode.
    fs::remove_file(&dest).unwrap();
    fs::write(&dest, b"sentinel").unwrap();
    let refused = Command::new(bin)
        .args(["install", "--target-dir"])
        .arg(&target_dir)
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert_eq!(fs::read(&dest).unwrap(), b"sentinel");

    // With --force (as invoked by legacy `update`), binary is overwritten cleanly.
    let forced = Command::new(bin)
        .args(["install", "--target-dir"])
        .arg(&target_dir)
        .arg("--force")
        .output()
        .unwrap();
    assert!(
        forced.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let ver2 = Command::new(&dest).arg("--version").output().unwrap();
    assert!(ver2.status.success());
}

#[cfg(unix)]
#[test]
fn install_sh_reads_claude_registration_prompt_from_dev_tty_when_piped() {
    use std::os::unix::fs::PermissionsExt as _;

    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let tmp = TempDir::new().unwrap();
    let release_dir = tmp.path().join("release");
    let install_dir = tmp.path().join("bin");
    let stub_bin = tmp.path().join("stub-bin");
    let claude_log = tmp.path().join("claude-args.log");
    fs::create_dir_all(&release_dir).unwrap();
    fs::create_dir_all(&stub_bin).unwrap();

    let payload = b"#!/bin/sh\necho ok\n";
    let sum = sha256_hex(payload);
    fs::write(release_dir.join(asset), payload).unwrap();
    fs::write(
        release_dir.join("SHA256SUMS.txt"),
        format!("{sum}  {asset}\n"),
    )
    .unwrap();

    let fake_claude = stub_bin.join("claude");
    fs::write(
        &fake_claude,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then echo 'claude 1.0.0'; exit 0; fi\n\
             printf '%s\\n' \"$*\" >> \"{}\"\n",
            claude_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();
    let shim_path = format!(
        "{}:{}",
        stub_bin.display(),
        path_without_bins(tmp.path(), &["claude", "gh"])
    );

    // Run `bash -s -- ...` with install.sh piped over stdin (like `curl | bash`)
    // inside a fresh PTY so `/dev/tty` is openable while stdin is NOT a tty.
    let py_driver = r#"
import fcntl, os, pty, select, subprocess, sys, termios

script_path, install_dir, release_url, settings_path = sys.argv[1:5]
with open(script_path, "rb") as fh:
    script_bytes = fh.read()

master, slave = pty.openpty()

def attach_ctty():
    os.setsid()
    fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

proc = subprocess.Popen(
    [
        "bash", "-s", "--",
        "--install-dir", install_dir,
        "--release-url", release_url,
        "--claude-settings", settings_path,
    ],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    preexec_fn=attach_ctty,
    close_fds=True,
)
proc.stdin.write(script_bytes)
proc.stdin.close()

sent = False
buf = b""
while True:
    r, _, _ = select.select([master], [], [], 0.1)
    if master in r:
        try:
            chunk = os.read(master, 4096)
        except OSError:
            chunk = b""
        if chunk:
            buf += chunk
            if not sent and b"[y/N]" in buf:
                os.write(master, b"y")
                sent = True
    if proc.poll() is not None:
        break

out, err = proc.communicate(timeout=10)
os.close(master)
os.close(slave)
if proc.returncode != 0:
    sys.stderr.buffer.write(err)
    sys.exit(proc.returncode)
if not sent:
    sys.stderr.write("prompt did not appear on /dev/tty\n")
    sys.exit(2)
"#;

    let out = Command::new("python3")
        .args(["-c", py_driver])
        .arg(install_sh_path())
        .arg(&install_dir)
        .arg(format!("file://{}", release_dir.display()))
        .arg(tmp.path().join("missing.json"))
        .env("PATH", &shim_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "pty driver failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let logged = fs::read_to_string(&claude_log).unwrap();
    assert!(
        logged.contains("mcp add rust-docs -s user"),
        "expected claude mcp add call, got: {logged}"
    );
}

#[cfg(unix)]
#[test]
fn install_sh_detects_platforms_musl_and_windows_exe_fallback() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = TempDir::new().unwrap();
    let probe = |os: &str, arch: &str, ldd_output: Option<&str>| -> Option<String> {
        let shim = tmp.path().join(format!(
            "uname-{os}-{arch}-{}",
            ldd_output.unwrap_or("none").len()
        ));
        fs::create_dir_all(&shim).unwrap();
        let fake_uname = shim.join("uname");
        fs::write(
            &fake_uname,
            format!(
                "#!/bin/sh\n\
                 case \"$1\" in\n\
                   -s) echo '{os}' ;;\n\
                   -m) echo '{arch}' ;;\n\
                   *) echo '{os}' ;;\n\
                 esac\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_uname, fs::Permissions::from_mode(0o755)).unwrap();

        let fake_ldd = shim.join("ldd");
        let ldd_body = match ldd_output {
            Some(text) => format!("#!/bin/sh\necho '{text}'\n"),
            None => "#!/bin/sh\necho 'ldd (GNU libc) 2.35'\n".to_owned(),
        };
        fs::write(&fake_ldd, ldd_body).unwrap();
        fs::set_permissions(&fake_ldd, fs::Permissions::from_mode(0o755)).unwrap();

        let path = format!(
            "{}:{}",
            shim.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = Command::new("bash")
            .env("PATH", path)
            .args([
                "-c",
                r#"eval "$(sed -n '/^command_exists()/,/^}/p; /^is_musl_linux()/,/^}/p; /^detect_asset()/,/^}/p' "$1")"; detect_asset"#,
                "--",
            ])
            .arg(install_sh_path())
            .output()
            .unwrap();
        if out.status.success() {
            Some(String::from_utf8(out.stdout).unwrap().trim().to_owned())
        } else {
            None
        }
    };

    assert_eq!(
        probe("Darwin", "arm64", None).as_deref(),
        Some("rust-docs-mcp-aarch64-apple-darwin")
    );
    assert_eq!(
        probe("Darwin", "x86_64", None).as_deref(),
        Some("rust-docs-mcp-x86_64-apple-darwin")
    );
    assert_eq!(
        probe("Linux", "x86_64", None).as_deref(),
        Some("rust-docs-mcp-x86_64-unknown-linux-gnu")
    );
    assert_eq!(
        probe("Linux", "aarch64", None).as_deref(),
        Some("rust-docs-mcp-aarch64-unknown-linux-gnu")
    );
    assert_eq!(
        probe("Linux", "x86_64", Some("musl libc (x86_64)")),
        None,
        "musl Linux must not pick a glibc binary"
    );
    for win_os in ["MINGW64_NT-10.0", "MSYS_NT-10.0", "CYGWIN_NT-10.0"] {
        assert_eq!(
            probe(win_os, "x86_64", None).as_deref(),
            Some("rust-docs-mcp-x86_64-pc-windows-msvc.exe")
        );
    }
    assert_eq!(probe("FreeBSD", "x86_64", None), None);

    // Windows shell cargo fallback copies `rust-docs-mcp.exe`.
    let win_shim = tmp.path().join("win-fallback-shim");
    fs::create_dir_all(&win_shim).unwrap();
    let fake_uname = win_shim.join("uname");
    fs::write(
        &fake_uname,
        "#!/bin/sh\ncase \"$1\" in -s) echo MINGW64_NT-10.0 ;; -m) echo aarch64 ;; esac\n",
    )
    .unwrap();
    fs::set_permissions(&fake_uname, fs::Permissions::from_mode(0o755)).unwrap();
    let fake_cargo = win_shim.join("cargo");
    fs::write(
        &fake_cargo,
        "#!/bin/sh\n\
         root=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           if [ \"$1\" = \"--root\" ]; then root=\"$2\"; shift 2; continue; fi\n\
           shift\n\
         done\n\
         mkdir -p \"$root/bin\"\n\
         printf 'win-exe-bytes' > \"$root/bin/rust-docs-mcp.exe\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_cargo, fs::Permissions::from_mode(0o755)).unwrap();

    let release_dir = tmp.path().join("win-release");
    fs::create_dir_all(&release_dir).unwrap();
    fs::write(
        release_dir.join("SHA256SUMS.txt"),
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  other\n",
    )
    .unwrap();
    let install_dir = tmp.path().join("win-bin");
    let path = format!(
        "{}:{}",
        win_shim.display(),
        path_without_bins(tmp.path(), &["claude", "gh"])
    );
    let out = Command::new("bash")
        .arg(install_sh_path())
        .env("PATH", path)
        .args(["--install-dir"])
        .arg(&install_dir)
        .args([
            "--release-url",
            &format!("file://{}", release_dir.display()),
        ])
        .args(["--claude-settings"])
        .arg(tmp.path().join("missing.json"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "windows cargo fallback failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(install_dir.join("rust-docs-mcp.exe")).unwrap(),
        b"win-exe-bytes"
    );
}

#[tokio::test]
async fn update_refuses_symlinks_and_package_managed_paths_keeps_mode_and_times_out_stalls() {
    let tmp = TempDir::new().unwrap();
    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let payload = b"#!/bin/sh\necho updated\n";
    let sum = sha256_hex(payload);
    let sums = format!("{sum}  {asset}\n");

    // 1. Package-managed paths are refused.
    for managed in [
        "/nix/store/abc123-rust-docs-mcp/bin/rust-docs-mcp",
        "/opt/homebrew/Cellar/rust-docs-mcp/1.0.0/bin/rust-docs-mcp",
        "/usr/bin/rust-docs-mcp",
    ] {
        let err = cli::ensure_updatable_target(Path::new(managed)).unwrap_err();
        assert!(
            matches!(err, CliError::PackageManagedTarget { path: _, reason: _ }),
            "expected PackageManagedTarget for {managed}, got {err:?}"
        );
    }

    // 2. Symlink target is refused and neither symlink nor real file is modified.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let real_bin = tmp.path().join("real-bin");
        let link_bin = tmp.path().join("link-bin");
        fs::write(&real_bin, b"original-real").unwrap();
        symlink(&real_bin, &link_bin).unwrap();

        let err = cli::install_verified_binary(&sums, asset, payload, &link_bin).unwrap_err();
        assert!(
            matches!(err, CliError::PackageManagedTarget { path: _, reason: _ }),
            "expected PackageManagedTarget for symlink, got {err:?}"
        );
        assert!(
            fs::symlink_metadata(&link_bin)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&real_bin).unwrap(), b"original-real");

        // 3. Existing file mode (0o700) is preserved across atomic replacement.
        let mode_target = tmp.path().join("mode-700-bin");
        fs::write(&mode_target, b"old-700").unwrap();
        fs::set_permissions(&mode_target, fs::Permissions::from_mode(0o700)).unwrap();
        cli::install_verified_binary(&sums, asset, payload, &mode_target).unwrap();
        let mode = fs::metadata(&mode_target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o700,
            "update must preserve original binary permissions"
        );
    }

    // 4. Slow/stalled connection is bounded by read/total timeouts.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_clone = std::sync::Arc::clone(&stop);
    let stall_handle = std::thread::spawn(move || {
        let mut accepted = None;
        while !stop_clone.load(std::sync::atomic::Ordering::Relaxed) {
            if accepted.is_none()
                && let Ok((stream, _)) = listener.accept()
            {
                accepted = Some(stream);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        drop(accepted);
    });

    let stall_target = tmp.path().join("stall-target");
    let stall_url = format!("http://{addr}/direct");
    let err = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: None,
            release_url: Some(&stall_url),
            force: false,
            current_version: env!("CARGO_PKG_VERSION"),
            transport: cli::TransportSecurity::AllowInsecureHttpForTests,
            timeouts: cli::UpdateTimeouts {
                connect: std::time::Duration::from_secs(5),
                read: std::time::Duration::from_millis(200),
                total: std::time::Duration::from_millis(500),
            },
            attestation: cli::AttestationPolicy::SkipMissingGh,
        },
        &stall_target,
    )
    .await
    .unwrap_err();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = stall_handle.join();
    assert!(
        matches!(err, CliError::Http(_)),
        "expected HTTP timeout error, got {err:?}"
    );
    assert!(!stall_target.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn attestation_verification_uses_gh_when_present_and_falls_back_when_absent() {
    use std::os::unix::fs::PermissionsExt as _;

    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let payload = b"#!/bin/sh\necho attested\n".to_vec();
    let sum = sha256_hex(&payload);
    let sums_body = format!("{sum}  {asset}\n").into_bytes();

    let mut routes = HashMap::new();
    routes.insert(
        "/direct/SHA256SUMS.txt".to_owned(),
        MockHttpResponse::Ok(sums_body),
    );
    routes.insert(
        format!("/direct/{asset}"),
        MockHttpResponse::Ok(payload.clone()),
    );
    let server = LocalHttpServer::start(routes);
    let direct_url = format!("{}/direct", server.base_url);

    let tmp = TempDir::new().unwrap();
    let ok_gh_dir = tmp.path().join("gh-ok");
    let fail_gh_dir = tmp.path().join("gh-fail");
    fs::create_dir_all(&ok_gh_dir).unwrap();
    fs::create_dir_all(&fail_gh_dir).unwrap();
    let gh_log = tmp.path().join("gh-args.log");

    let ok_gh = ok_gh_dir.join("gh");
    fs::write(
        &ok_gh,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nexit 0\n",
            gh_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ok_gh, fs::Permissions::from_mode(0o755)).unwrap();

    let fail_gh = fail_gh_dir.join("gh");
    fs::write(
        &fail_gh,
        "#!/bin/sh\n\
         if [ \"$1\" = \"attestation\" ] && [ \"$2\" = \"--help\" ]; then exit 0; fi\n\
         if [ \"$1\" = \"auth\" ] && [ \"$2\" = \"status\" ]; then exit 0; fi\n\
         echo 'invalid bundle' >&2\n\
         exit 1\n",
    )
    .unwrap();
    fs::set_permissions(&fail_gh, fs::Permissions::from_mode(0o755)).unwrap();

    let unsupported_gh_dir = tmp.path().join("gh-unsupported");
    let unauth_gh_dir = tmp.path().join("gh-unauth");
    fs::create_dir_all(&unsupported_gh_dir).unwrap();
    fs::create_dir_all(&unauth_gh_dir).unwrap();

    // Simulates older distro gh (e.g. Debian 12 2.23.0 / Ubuntu 22.04 2.4.0) with no `attestation`.
    let unsupported_gh = unsupported_gh_dir.join("gh");
    fs::write(
        &unsupported_gh,
        "#!/bin/sh\n\
         if [ \"$1\" = \"attestation\" ]; then echo 'unknown command' >&2; exit 1; fi\n\
         exit 0\n",
    )
    .unwrap();
    fs::set_permissions(&unsupported_gh, fs::Permissions::from_mode(0o755)).unwrap();

    // Simulates logged-out gh where `gh auth status` exits 4.
    let unauth_gh = unauth_gh_dir.join("gh");
    fs::write(
        &unauth_gh,
        "#!/bin/sh\n\
         if [ \"$1\" = \"attestation\" ] && [ \"$2\" = \"--help\" ]; then exit 0; fi\n\
         if [ \"$1\" = \"auth\" ] && [ \"$2\" = \"status\" ]; then echo 'not logged in' >&2; exit 4; fi\n\
         echo 'must authenticate' >&2\n\
         exit 4\n",
    )
    .unwrap();
    fs::set_permissions(&unauth_gh, fs::Permissions::from_mode(0o755)).unwrap();

    // 1. CLI update with passing gh verifies attestation.
    let cli_ok = tmp.path().join("cli-ok");
    let res = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: None,
            release_url: Some(&direct_url),
            force: false,
            current_version: env!("CARGO_PKG_VERSION"),
            transport: cli::TransportSecurity::AllowInsecureHttpForTests,
            timeouts: cli::UpdateTimeouts::default(),
            attestation: cli::AttestationPolicy::ExplicitGh(ok_gh.clone()),
        },
        &cli_ok,
    )
    .await
    .unwrap();
    assert_eq!(
        res,
        cli::UpdateOutcome::Updated {
            asset,
            sha256: sum.clone(),
            tag: None,
            attestation: cli::AttestationStatus::Verified,
        }
    );
    assert!(
        fs::read_to_string(&gh_log)
            .unwrap()
            .contains("attestation verify")
    );
    assert!(
        fs::read_to_string(&gh_log)
            .unwrap()
            .contains("--repo snowmead/rust-docs-mcp")
    );

    // 2. CLI update with failing gh refuses to install and leaves target untouched.
    let cli_fail = tmp.path().join("cli-fail");
    fs::write(&cli_fail, b"keep-old").unwrap();
    let err = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: None,
            release_url: Some(&direct_url),
            force: false,
            current_version: env!("CARGO_PKG_VERSION"),
            transport: cli::TransportSecurity::AllowInsecureHttpForTests,
            timeouts: cli::UpdateTimeouts::default(),
            attestation: cli::AttestationPolicy::ExplicitGh(fail_gh.clone()),
        },
        &cli_fail,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            err,
            CliError::AttestationFailed {
                asset: _,
                detail: _
            }
        ),
        "expected AttestationFailed, got {err:?}"
    );
    assert_eq!(fs::read(&cli_fail).unwrap(), b"keep-old");

    // 3. CLI update when gh binary is missing falls back to checksum only.
    let cli_missing = tmp.path().join("cli-missing");
    let res = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: None,
            release_url: Some(&direct_url),
            force: false,
            current_version: env!("CARGO_PKG_VERSION"),
            transport: cli::TransportSecurity::AllowInsecureHttpForTests,
            timeouts: cli::UpdateTimeouts::default(),
            attestation: cli::AttestationPolicy::ExplicitGh(tmp.path().join("no-such-gh")),
        },
        &cli_missing,
    )
    .await
    .unwrap();
    assert_eq!(
        res,
        cli::UpdateOutcome::Updated {
            asset,
            sha256: sum.clone(),
            tag: None,
            attestation: cli::AttestationStatus::SkippedGhMissing,
        }
    );

    // 3b. CLI update when gh lacks `attestation` falls back to checksum only.
    let cli_unsupported = tmp.path().join("cli-unsupported");
    let res = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: None,
            release_url: Some(&direct_url),
            force: false,
            current_version: env!("CARGO_PKG_VERSION"),
            transport: cli::TransportSecurity::AllowInsecureHttpForTests,
            timeouts: cli::UpdateTimeouts::default(),
            attestation: cli::AttestationPolicy::ExplicitGh(unsupported_gh),
        },
        &cli_unsupported,
    )
    .await
    .unwrap();
    assert_eq!(
        res,
        cli::UpdateOutcome::Updated {
            asset,
            sha256: sum.clone(),
            tag: None,
            attestation: cli::AttestationStatus::SkippedGhUnsupported,
        }
    );
    assert_eq!(fs::read(&cli_unsupported).unwrap(), payload);

    // 3c. CLI update when gh is logged out falls back to checksum only.
    let cli_unauth = tmp.path().join("cli-unauth");
    let res = cli::run_update_with_options(
        &cli::UpdateOptions {
            version: None,
            release_url: Some(&direct_url),
            force: false,
            current_version: env!("CARGO_PKG_VERSION"),
            transport: cli::TransportSecurity::AllowInsecureHttpForTests,
            timeouts: cli::UpdateTimeouts::default(),
            attestation: cli::AttestationPolicy::ExplicitGh(unauth_gh),
        },
        &cli_unauth,
    )
    .await
    .unwrap();
    assert_eq!(
        res,
        cli::UpdateOutcome::Updated {
            asset,
            sha256: sum,
            tag: None,
            attestation: cli::AttestationStatus::SkippedGhUnauthenticated,
        }
    );
    assert_eq!(fs::read(&cli_unauth).unwrap(), payload);

    // 4. install.sh with stubbed passing gh, failing gh, and missing gh.
    let no_gh_path = path_without_bins(tmp.path(), &["claude", "gh"]);
    let ok_path = format!("{}:{no_gh_path}", ok_gh_dir.display());
    let fail_path = format!("{}:{no_gh_path}", fail_gh_dir.display());

    let sh_ok_dir = tmp.path().join("sh-ok");
    let out = Command::new("bash")
        .arg(install_sh_path())
        .env("PATH", &ok_path)
        .env("RUST_DOCS_MCP_ALLOW_INSECURE_TEST_HTTP", "1")
        .args(["--install-dir"])
        .arg(&sh_ok_dir)
        .args(["--release-url", &direct_url])
        .args(["--claude-settings"])
        .arg(tmp.path().join("missing.json"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("Verified GitHub build provenance attestation")
    );

    let sh_fail_dir = tmp.path().join("sh-fail");
    let out = Command::new("bash")
        .arg(install_sh_path())
        .env("PATH", &fail_path)
        .env("RUST_DOCS_MCP_ALLOW_INSECURE_TEST_HTTP", "1")
        .args(["--install-dir"])
        .arg(&sh_fail_dir)
        .args(["--release-url", &direct_url])
        .args(["--claude-settings"])
        .arg(tmp.path().join("missing.json"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "failing gh attestation must refuse install"
    );
    assert!(!sh_fail_dir.join("rust-docs-mcp").exists());

    let sh_fallback_dir = tmp.path().join("sh-fallback");
    let out = Command::new("bash")
        .arg(install_sh_path())
        .env("PATH", &no_gh_path)
        .env("RUST_DOCS_MCP_ALLOW_INSECURE_TEST_HTTP", "1")
        .args(["--install-dir"])
        .arg(&sh_fallback_dir)
        .args(["--release-url", &direct_url])
        .args(["--claude-settings"])
        .arg(tmp.path().join("missing.json"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("gh not installed; verified SHA-256 checksum only")
    );
    assert_eq!(
        fs::read(sh_fallback_dir.join("rust-docs-mcp")).unwrap(),
        payload
    );

    // 5. install.sh falls back cleanly when gh lacks `attestation` or is logged out.
    for (label, dir, expected_note) in [
        (
            "unsupported",
            &unsupported_gh_dir,
            "gh does not support 'attestation'; verified SHA-256 checksum only",
        ),
        (
            "unauth",
            &unauth_gh_dir,
            "gh is not authenticated; verified SHA-256 checksum only",
        ),
    ] {
        let sh_dir = tmp.path().join(format!("sh-{label}"));
        let custom_path = format!("{}:{no_gh_path}", dir.display());
        let out = Command::new("bash")
            .arg(install_sh_path())
            .env("PATH", &custom_path)
            .env("RUST_DOCS_MCP_ALLOW_INSECURE_TEST_HTTP", "1")
            .args(["--install-dir"])
            .arg(&sh_dir)
            .args(["--release-url", &direct_url])
            .args(["--claude-settings"])
            .arg(tmp.path().join("missing.json"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "[{label}] install.sh should fall back to SHA-256, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            stdout.contains(expected_note),
            "[{label}] expected note `{expected_note}` in stdout:\n{stdout}"
        );
        assert_eq!(fs::read(sh_dir.join("rust-docs-mcp")).unwrap(), payload);
    }
}

#[test]
fn release_workflow_sets_gh_repo_for_release_create() {
    let wf = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/release.yml"),
    )
    .unwrap();
    assert!(
        wf.contains("GH_REPO: ${{ github.repository }}"),
        "publish step must set GH_REPO so gh release create works without a git checkout"
    );
}

#[test]
fn release_workflow_pins_all_actions_by_sha_and_disables_checkout_credentials() {
    let workflows_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    for name in ["release.yml", "rust.yml", "nix.yml"] {
        let wf = fs::read_to_string(workflows_dir.join(name)).unwrap();
        let mut uses_count = 0usize;
        for line in wf.lines() {
            let trimmed = line.trim();
            let Some(rest) = trimmed
                .strip_prefix("uses:")
                .or_else(|| trimmed.strip_prefix("- uses:"))
            else {
                continue;
            };
            uses_count += 1;
            let rest = rest.trim();
            let (action_ref, comment) = rest.split_once('#').unwrap_or_else(|| {
                panic!("{name}: pinned action must include a version comment: {line}")
            });
            assert!(
                !comment.trim().is_empty(),
                "{name}: empty version comment: {line}"
            );
            let (_, sha) = action_ref
                .trim()
                .split_once('@')
                .unwrap_or_else(|| panic!("{name}: action must specify @SHA: {line}"));
            assert!(
                sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
                "{name}: action must be pinned to a 40-char commit SHA, got: {line}"
            );
        }
        assert!(
            uses_count >= 3,
            "{name}: expected at least 3 pinned actions"
        );
        assert!(
            wf.contains("persist-credentials: false"),
            "{name}: checkout must disable credential persistence"
        );
    }
    let release_wf = fs::read_to_string(workflows_dir.join("release.yml")).unwrap();
    assert!(release_wf.contains("toolchain:"));
}

#[cfg(unix)]
#[test]
fn install_sh_falls_back_to_cargo_when_installed_binary_fails_version_check() {
    use std::os::unix::fs::PermissionsExt as _;

    let wf = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/release.yml"),
    )
    .unwrap();
    assert!(wf.contains("ubuntu-22.04"));
    assert!(wf.contains("objdump -T"));

    let asset = cli::release_asset_for(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let tmp = TempDir::new().unwrap();
    let release_dir = tmp.path().join("release");
    let install_dir = tmp.path().join("bin");
    let stub_bin = tmp.path().join("stub-bin");
    let cargo_log = tmp.path().join("cargo.log");
    fs::create_dir_all(&release_dir).unwrap();
    fs::create_dir_all(&stub_bin).unwrap();

    // Prebuilt payload exits 127 on --version (simulating missing GLIBC symbol).
    let broken_payload = b"#!/bin/sh\nexit 127\n";
    let sum = sha256_hex(broken_payload);
    fs::write(release_dir.join(asset), broken_payload).unwrap();
    fs::write(
        release_dir.join("SHA256SUMS.txt"),
        format!("{sum}  {asset}\n"),
    )
    .unwrap();

    let fake_cargo = stub_bin.join("cargo");
    fs::write(
        &fake_cargo,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> \"{}\"\n\
             root=\"\"\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = \"--root\" ]; then root=\"$2\"; shift 2; continue; fi\n\
               shift\n\
             done\n\
             mkdir -p \"$root/bin\"\n\
             printf '#!/bin/sh\\necho cargo-fallback-ok\\n' > \"$root/bin/rust-docs-mcp\"\n\
             chmod 0755 \"$root/bin/rust-docs-mcp\"\n",
            cargo_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let shim_path = format!(
        "{}:{}",
        stub_bin.display(),
        path_without_bins(tmp.path(), &["claude", "gh"])
    );

    let out = Command::new("bash")
        .arg(install_sh_path())
        .env("PATH", &shim_path)
        .args(["--install-dir"])
        .arg(&install_dir)
        .args([
            "--release-url",
            &format!("file://{}", release_dir.display()),
        ])
        .args(["--claude-settings"])
        .arg(tmp.path().join("missing.json"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected cargo fallback to succeed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        cargo_log.exists(),
        "cargo fallback should have been invoked"
    );
    let installed = fs::read_to_string(install_dir.join("rust-docs-mcp")).unwrap();
    assert!(installed.contains("cargo-fallback-ok"));

    // If a previous binary existed and cargo fallback fails, restore the previous binary.
    let restore_dir = tmp.path().join("restore-bin");
    fs::create_dir_all(&restore_dir).unwrap();
    let existing = restore_dir.join("rust-docs-mcp");
    let prev_content = "#!/bin/sh\necho previous-working-binary\n";
    fs::write(&existing, prev_content).unwrap();
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).unwrap();

    let fail_cargo_dir = tmp.path().join("fail-cargo-bin");
    fs::create_dir_all(&fail_cargo_dir).unwrap();
    let fail_cargo = fail_cargo_dir.join("cargo");
    fs::write(&fail_cargo, "#!/bin/sh\necho 'build failed' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&fail_cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let fail_path = format!(
        "{}:{}",
        fail_cargo_dir.display(),
        path_without_bins(tmp.path(), &["claude", "gh"])
    );

    let fail_out = Command::new("bash")
        .arg(install_sh_path())
        .env("PATH", &fail_path)
        .args(["--install-dir"])
        .arg(&restore_dir)
        .args([
            "--release-url",
            &format!("file://{}", release_dir.display()),
        ])
        .args(["--claude-settings"])
        .arg(tmp.path().join("missing.json"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !fail_out.status.success(),
        "failing cargo fallback must exit non-zero"
    );
    assert_eq!(
        fs::read_to_string(&existing).unwrap(),
        prev_content,
        "previous binary must be restored when cargo fallback fails"
    );
}

#[test]
fn release_matrix_assets_match_cli_and_installer() {
    let wf = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/release.yml"),
    )
    .unwrap();
    assert!(wf.contains("workflow_dispatch:"));
    assert!(wf.contains("pull_request:"));

    let mut matrix_assets: Vec<String> = wf
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("asset:")
                .map(|rest| rest.trim().to_owned())
        })
        .collect();
    matrix_assets.sort();
    assert_eq!(matrix_assets.len(), 5, "expected 5 release targets");

    let mut cli_assets: Vec<String> = [
        ("macos", "aarch64"),
        ("macos", "x86_64"),
        ("linux", "x86_64"),
        ("linux", "aarch64"),
        ("windows", "x86_64"),
    ]
    .into_iter()
    .map(|(os, arch)| cli::release_asset_for(os, arch).unwrap().to_owned())
    .collect();
    cli_assets.sort();
    assert_eq!(
        matrix_assets, cli_assets,
        "release.yml matrix assets must match cli::release_asset_for"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = TempDir::new().unwrap();
        let mut sh_assets = Vec::new();
        for (os, arch) in [
            ("Darwin", "arm64"),
            ("Darwin", "x86_64"),
            ("Linux", "x86_64"),
            ("Linux", "aarch64"),
            ("MINGW64_NT-10.0", "x86_64"),
        ] {
            let shim = tmp.path().join(format!("mat-{os}-{arch}"));
            fs::create_dir_all(&shim).unwrap();
            let fake_uname = shim.join("uname");
            fs::write(
                &fake_uname,
                format!("#!/bin/sh\ncase \"$1\" in -s) echo '{os}' ;; -m) echo '{arch}' ;; esac\n"),
            )
            .unwrap();
            fs::set_permissions(&fake_uname, fs::Permissions::from_mode(0o755)).unwrap();
            let fake_ldd = shim.join("ldd");
            fs::write(&fake_ldd, "#!/bin/sh\necho 'ldd (GNU libc) 2.35'\n").unwrap();
            fs::set_permissions(&fake_ldd, fs::Permissions::from_mode(0o755)).unwrap();
            let path = format!(
                "{}:{}",
                shim.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let out = Command::new("bash")
                .env("PATH", path)
                .args([
                    "-c",
                    r#"eval "$(sed -n '/^command_exists()/,/^}/p; /^is_musl_linux()/,/^}/p; /^detect_asset()/,/^}/p' "$1")"; detect_asset"#,
                    "--",
                ])
                .arg(install_sh_path())
                .output()
                .unwrap();
            assert!(out.status.success(), "detect_asset failed for {os}/{arch}");
            sh_assets.push(String::from_utf8(out.stdout).unwrap().trim().to_owned());
        }
        sh_assets.sort();
        assert_eq!(
            matrix_assets, sh_assets,
            "release.yml matrix assets must match install.sh detect_asset"
        );
    }
}
