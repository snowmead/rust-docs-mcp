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
    let dry = Command::new("bash")
        .arg(install_sh_path())
        .args(["--dry-run", "--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&settings_path)
        .args(["--release-url", &release_url])
        .stdin(Stdio::null())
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
    let run = Command::new("bash")
        .arg(install_sh_path())
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&settings_path)
        .args(["--release-url", &release_url])
        .stdin(Stdio::null())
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
    let second = Command::new("bash")
        .arg(install_sh_path())
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&settings_path)
        .args(["--release-url", &release_url])
        .stdin(Stdio::null())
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
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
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
    fs::write(release_dir.join("SHA256SUMS.txt"), format!("{sum}  {asset}\n")).unwrap();
    let release_url = format!("file://{}", release_dir.display());

    // 1. No prior rust-docs entries: leave settings untouched and print suggested list.
    let no_prior = tmp.path().join("no-prior.json");
    let no_prior_raw = r#"{"permissions":{"allow":["Read","Bash(cargo test)"]}}"#;
    fs::write(&no_prior, no_prior_raw).unwrap();
    let out = Command::new("bash")
        .arg(install_sh_path())
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&no_prior)
        .args(["--release-url", &release_url])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Suggested Claude Code permissions.allow"), "stdout:\n{stdout}");
    assert_eq!(fs::read_to_string(&no_prior).unwrap(), no_prior_raw);

    // 2. Single old entry maps to single new entry; never adds remove_crate or unrelated tools.
    let single = tmp.path().join("single.json");
    fs::write(
        &single,
        r#"{"permissions":{"allow":["Read","mcp__rust-docs__get_item_docs"]}}"#,
    )
    .unwrap();
    let out = Command::new("bash")
        .arg(install_sh_path())
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&single)
        .args(["--release-url", &release_url])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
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
    let out = Command::new("bash")
        .arg(install_sh_path())
        .args(["--install-dir"])
        .arg(&install_dir)
        .args(["--claude-settings"])
        .arg(&no_remove)
        .args(["--release-url", &release_url])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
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
