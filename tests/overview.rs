//! Offline and integration tests for `crate_overview`: structure tree, `max_depth`,
//! `focus`, features, direct deps, local multi-target `cargo metadata` trees, and
//! MCP stdio registration.

mod common;

use common::crate_archive::{crate_archive, sha256_hex};
use common::fixtures::get_item_params;
use common::mock_http::{MockHttp, response};
use common::stdio::{read_json_line, send_json};
use rust_docs_mcp::cache::{CacheSlot, DEFAULT_LRU_CAPACITY, DocsCache, write_atomic};
use rust_docs_mcp::cache_tools::SourceParam;
use rust_docs_mcp::docs_rs::{DocsRsClient, Endpoints};
use rust_docs_mcp::domain::{CrateName, CrateVersion, ItemPath};
use rust_docs_mcp::mcp::McpServer;
use rust_docs_mcp::overview::{
    CrateOverviewParams, OverviewSection, crate_overview, render_structure,
};
use rust_docs_mcp::query::IncludeSection;
use rust_docs_mcp::rustdoc;
use serde_json::{Value, json};
use std::fs;
use std::io::BufReader;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;
use tempfile::TempDir;

const SEMVER_V61: &[u8] = include_bytes!("fixtures/semver-1.0.28-v61.json.zst");
const ITOA_V61: &[u8] = include_bytes!("fixtures/itoa-1.0.19-v61.json.zst");
const CFG_IF_V46: &[u8] = include_bytes!("fixtures/cfg-if-1.0.1-v46.json.zst");

fn nested_fixture_json() -> &'static [u8] {
    br#"{
        "root": 0,
        "format_version": 61,
        "index": {
            "0": {
                "id": 0,
                "name": "demo",
                "visibility": "public",
                "inner": { "module": { "items": [1, 2, 10] } }
            },
            "1": {
                "id": 1,
                "name": "outer",
                "visibility": "public",
                "inner": { "module": { "items": [3, 4] } }
            },
            "2": {
                "id": 2,
                "visibility": "public",
                "inner": {
                    "use": {
                        "source": "hidden",
                        "name": "hidden",
                        "id": 20,
                        "is_glob": true
                    }
                }
            },
            "3": {
                "id": 3,
                "name": "inner",
                "visibility": "public",
                "inner": { "module": { "items": [5] } }
            },
            "4": {
                "id": 4,
                "name": "Widget",
                "visibility": "public",
                "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [6, 7, 8] } }
            },
            "5": {
                "id": 5,
                "name": "deep_fn",
                "visibility": "public",
                "inner": { "function": {} }
            },
            "6": {
                "id": 6,
                "inner": { "impl": { "trait": null, "items": [9], "is_synthetic": false, "blanket_impl": null } }
            },
            "7": {
                "id": 7,
                "inner": { "impl": { "trait": { "path": "Display" }, "items": [], "is_synthetic": false, "blanket_impl": null } }
            },
            "8": {
                "id": 8,
                "inner": { "impl": { "trait": { "path": "Send" }, "items": [], "is_synthetic": true, "blanket_impl": null } }
            },
            "9": {
                "id": 9,
                "name": "build",
                "visibility": "public",
                "inner": { "function": {} }
            },
            "10": {
                "id": 10,
                "name": "Runner",
                "visibility": "public",
                "inner": { "trait": { "items": [11] } }
            },
            "11": {
                "id": 11,
                "name": "run",
                "visibility": "public",
                "inner": { "function": {} }
            },
            "20": {
                "id": 20,
                "name": "hidden",
                "visibility": "default",
                "inner": { "module": { "items": [21] } }
            },
            "21": {
                "id": 21,
                "name": "Reexported",
                "visibility": "public",
                "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [] } }
            }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["demo"] },
            "1": { "crate_id": 0, "path": ["demo", "outer"] },
            "3": { "crate_id": 0, "path": ["demo", "outer", "inner"] },
            "4": { "crate_id": 0, "path": ["demo", "outer", "Widget"] },
            "5": { "crate_id": 0, "path": ["demo", "outer", "inner", "deep_fn"] },
            "10": { "crate_id": 0, "path": ["demo", "Runner"] },
            "21": { "crate_id": 0, "path": ["demo", "hidden", "Reexported"] }
        }
    }"#
}

#[test]
fn structure_renders_modules_impls_globs_and_honors_max_depth_and_focus() {
    let krate = rustdoc::parse_bytes(nested_fixture_json()).unwrap();
    let name: CrateName = "demo".parse().unwrap();
    let ver = CrateVersion::new("0.1.0".parse().unwrap());

    // Full tree includes nested modules, inherent + explicit trait impls (not synthetic Send),
    // trait associated items, and glob-reexported items.
    let full = render_structure(&krate, &name, &ver, None, None).unwrap();
    assert!(full.contains("pub mod demo"), "got:\n{full}");
    assert!(full.contains("  pub mod outer"), "got:\n{full}");
    assert!(full.contains("      pub fn deep_fn"), "got:\n{full}");
    assert!(full.contains("      impl: build"), "got:\n{full}");
    assert!(full.contains("      impl traits: Display"), "got:\n{full}");
    assert!(!full.contains("Send"), "synthetic impl leaked:\n{full}");
    assert!(
        full.contains("  pub trait Runner\n    items: run"),
        "got:\n{full}"
    );
    assert!(
        full.contains("  pub use hidden::*\n    pub struct Reexported"),
        "got:\n{full}"
    );

    // max_depth = 0: root only with item count.
    let d0 = render_structure(&krate, &name, &ver, None, Some(0)).unwrap();
    assert_eq!(d0, "pub mod demo (3 items)");

    // max_depth = 1: direct children only; nested module summarized and trait items omitted.
    let d1 = render_structure(&krate, &name, &ver, None, Some(1)).unwrap();
    assert!(d1.contains("  pub mod outer (2 items)"), "got:\n{d1}");
    assert!(!d1.contains("Widget"), "depth 2 leaked:\n{d1}");
    assert!(!d1.contains("items: run"), "trait items leaked:\n{d1}");
    assert!(!d1.contains("Reexported"), "glob children leaked:\n{d1}");

    // max_depth = 2: includes Widget and inner (1 items), omits deep_fn and Widget impls.
    let d2 = render_structure(&krate, &name, &ver, None, Some(2)).unwrap();
    assert!(d2.contains("    pub mod inner (1 items)"), "got:\n{d2}");
    assert!(d2.contains("    pub struct Widget"), "got:\n{d2}");
    assert!(!d2.contains("deep_fn"), "depth 3 leaked:\n{d2}");
    assert!(!d2.contains("impl: build"), "depth 3 impl leaked:\n{d2}");

    // focus on nested module (omitted crate prefix works).
    let focus_mod: ItemPath = "outer".parse().unwrap();
    let focused = render_structure(&krate, &name, &ver, Some(&focus_mod), Some(1)).unwrap();
    assert!(
        focused.starts_with("pub mod demo::outer\n"),
        "got:\n{focused}"
    );
    assert!(
        focused.contains("  pub mod inner (1 items)"),
        "got:\n{focused}"
    );
    assert!(focused.contains("  pub struct Widget"), "got:\n{focused}");
    assert!(!focused.contains("Runner"), "sibling leaked:\n{focused}");

    // focus on struct shows its impls at depth 1.
    let focus_ty: ItemPath = "demo::outer::Widget".parse().unwrap();
    let focused_ty = render_structure(&krate, &name, &ver, Some(&focus_ty), None).unwrap();
    assert_eq!(
        focused_ty,
        "pub struct demo::outer::Widget\n  impl: build\n  impl traits: Display"
    );

    // focus on missing path returns a clear error.
    let missing: ItemPath = "demo::nope".parse().unwrap();
    assert!(render_structure(&krate, &name, &ver, Some(&missing), None).is_err());

    // Real multi-version fixtures (v46 and v61) render cleanly.
    for (bytes, crate_str, ver_str, expected) in [
        (SEMVER_V61, "semver", "1.0.28", "pub struct Version"),
        (ITOA_V61, "itoa", "1.0.19", "pub trait Integer"),
        (CFG_IF_V46, "cfg-if", "1.0.1", "pub macro cfg_if"),
    ] {
        let parsed = rustdoc::parse_bytes(bytes).unwrap();
        let cn: CrateName = crate_str.parse().unwrap();
        let cv = CrateVersion::new(ver_str.parse().unwrap());
        let out = render_structure(&parsed, &cn, &cv, None, None).unwrap();
        assert!(out.contains(expected), "for {crate_str} got:\n{out}");
    }
}

/// Creates a multi-target local Cargo crate (1 lib + 2 bins + local path diamond deps)
/// inside the cache's `source/` folder so `cargo metadata` runs completely offline.
fn write_multi_target_local_crate(source_dir: &Path) {
    let write = |rel: &str, body: &str| {
        let p = source_dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    };

    write(
        "Cargo.toml",
        r#"[package]
name = "multi-app"
version = "0.1.0"
edition = "2024"

[lib]
name = "multi_app"
path = "src/lib.rs"

[[bin]]
name = "cli-a"
path = "src/bin/cli_a.rs"

[[bin]]
name = "cli-b"
path = "src/bin/cli_b.rs"

[features]
default = ["fast"]
fast = []
extra = ["dep:opt-crate"]

[dependencies]
helper-a = { path = "crates/helper-a" }
helper-b = { path = "crates/helper-b" }
renamed-dep = { package = "opt-crate", path = "crates/opt-crate", optional = true }
opt-crate = { path = "crates/opt-crate", optional = true }

[dev-dependencies]
dev-util = { path = "crates/dev-util" }
"#,
    );
    write("src/lib.rs", "pub struct App;\n");
    write("src/bin/cli_a.rs", "fn main() {}\n");
    write("src/bin/cli_b.rs", "fn main() {}\n");

    write(
        "crates/shared/Cargo.toml",
        "[package]\nname = \"shared\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
    );
    write("crates/shared/src/lib.rs", "");

    write(
        "crates/leaf/Cargo.toml",
        "[package]\nname = \"leaf\"\nversion = \"0.3.0\"\nedition = \"2024\"\n",
    );
    write("crates/leaf/src/lib.rs", "");

    // shared -> leaf so shared has children and gets `(*)` when visited twice.
    write(
        "crates/shared/Cargo.toml",
        "[package]\nname = \"shared\"\nversion = \"0.2.0\"\nedition = \"2024\"\n[dependencies]\nleaf = { path = \"../leaf\" }\n",
    );

    write(
        "crates/helper-a/Cargo.toml",
        "[package]\nname = \"helper-a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nshared = { path = \"../shared\" }\n",
    );
    write("crates/helper-a/src/lib.rs", "");

    write(
        "crates/helper-b/Cargo.toml",
        "[package]\nname = \"helper-b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nshared = { path = \"../shared\" }\n",
    );
    write("crates/helper-b/src/lib.rs", "");

    write(
        "crates/opt-crate/Cargo.toml",
        "[package]\nname = \"opt-crate\"\nversion = \"0.4.0\"\nedition = \"2024\"\n",
    );
    write("crates/opt-crate/src/lib.rs", "");

    write(
        "crates/dev-util/Cargo.toml",
        "[package]\nname = \"dev-util\"\nversion = \"0.5.0\"\nedition = \"2024\"\n",
    );
    write("crates/dev-util/src/lib.rs", "");
}

#[tokio::test]
async fn multi_target_local_fixture_overview_works_end_to_end_offline() {
    let dir = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let source = DocsRsClient::new().unwrap();

    let name: CrateName = "multi-app".parse().unwrap();
    let version = CrateVersion::new("0.1.0".parse().unwrap());
    let json_path = cache.crate_json_path(&name, &version);
    write_atomic(&json_path, nested_fixture_json()).unwrap();
    write_multi_target_local_crate(&json_path.parent().unwrap().join("source"));

    let (full, _) = crate_overview(
        &cache,
        &source,
        CrateOverviewParams {
            crate_name: "multi-app".to_owned(),
            version: Some("0.1.0".to_owned()),
            sections: Some(vec![
                OverviewSection::Structure,
                OverviewSection::Features,
                OverviewSection::Deps,
                OverviewSection::Tree,
            ]),
            max_depth: Some(2),
            focus: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        },
    )
    .await
    .expect("multi-target crate overview must succeed");

    assert!(full.contains("# multi-app 0.1.0"), "got:\n{full}");
    assert!(
        full.contains("## Structure\n\n```text\npub mod demo"),
        "got:\n{full}"
    );
    assert!(
        full.contains("## Features\n\n- `default`: fast"),
        "got:\n{full}"
    );
    assert!(full.contains("- `extra`: dep:opt-crate"), "got:\n{full}");
    assert!(full.contains("- `helper-a` `*` -> `0.1.0`"), "got:\n{full}");
    assert!(
        full.contains("- `opt-crate` (as `renamed-dep`) `*` [optional]"),
        "got:\n{full}"
    );
    assert!(
        full.contains("- `dev-util` `*` -> `0.5.0` [dev]"),
        "got:\n{full}"
    );
    assert!(
        full.contains(
            "## Dependency Tree\n\n```text\nmulti-app 0.1.0\n  helper-a 0.1.0\n    shared 0.2.0\n      leaf 0.3.0\n  helper-b 0.1.0\n    shared 0.2.0 (*)\n  dev-util 0.5.0 [dev]\n```"
        ),
        "got:\n{full}"
    );
    assert!(
        !json_path
            .parent()
            .unwrap()
            .join("source/Cargo.lock")
            .exists(),
        "crate_overview must never write Cargo.lock into the source tree"
    );

    // Empty sections returns header only.
    let (header_only, _) = crate_overview(
        &cache,
        &source,
        CrateOverviewParams {
            crate_name: "multi-app".to_owned(),
            version: None,
            sections: Some(vec![]),
            max_depth: None,
            focus: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(header_only, "# multi-app 0.1.0");

    // Warm call uses cached metadata.json quickly.
    let t0 = Instant::now();
    for _ in 0..20 {
        let (out, _) = crate_overview(
            &cache,
            &source,
            CrateOverviewParams {
                crate_name: "multi-app".to_owned(),
                version: Some("0.1.0".to_owned()),
                sections: Some(vec![OverviewSection::Structure, OverviewSection::Deps]),
                max_depth: None,
                focus: None,
                source: None,
                member: None,
                features: None,
                no_default_features: None,
                all_features: None,
            },
        )
        .await
        .unwrap();
        assert!(out.contains("helper-a"));
    }
    let avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / 20.0;
    assert!(avg_ms < 50.0, "warm overview too slow: {avg_ms:.2} ms/call");
}

#[test]
fn mcp_stdio_crate_overview_works_offline_for_docs_rs_only_cache() {
    let cache_dir = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name: CrateName = "semver".parse().unwrap();
    let version = CrateVersion::new("1.0.28".parse().unwrap());
    let json_path = cache.crate_json_path(&name, &version);
    write_atomic(&json_path, &rustdoc::decode_bytes(SEMVER_V61).unwrap()).unwrap();
    // Seed docs.rs-only metadata whose local `cargo metadata` run already failed.
    write_atomic(
        &json_path.parent().unwrap().join("metadata.json"),
        br#"{"features":"- `default`: std\n- `serde`: dep:serde\n- `std`","deps":"- `serde` `^1.0.194` [optional, no-default-features]","tree":null,"local_metadata":"unavailable"}"#,
    )
    .unwrap();
    let empty_cargo_home = TempDir::new().unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .env("CARGO_HOME", empty_cargo_home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "0.1.0" }
            }
        }),
    );
    let _ = read_json_line(&mut stdout);
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    // 1. Verify crate_overview is registered with read-only annotations.
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    );
    let list = read_json_line(&mut stdout);
    let tool = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "crate_overview")
        .expect("crate_overview must be registered");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    assert_eq!(tool["annotations"]["destructiveHint"], false);
    assert_eq!(tool["annotations"]["idempotentHint"], true);
    assert_eq!(tool["annotations"]["openWorldHint"], true);
    assert!(
        tool.get("outputSchema").is_some(),
        "crate_overview should publish outputSchema"
    );

    // 2. Call crate_overview with all 4 sections + focus + max_depth.
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "crate_overview",
                "arguments": {
                    "crate": "semver",
                    "sections": ["structure", "features", "deps", "tree"],
                    "focus": "Version",
                    "max_depth": 1
                }
            }
        }),
    );
    let resp = read_json_line(&mut stdout);
    assert_ne!(resp["result"]["isError"], true);
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("# semver 1.0.28"), "got:\n{text}");
    assert!(
        text.contains("pub struct semver::Version\n  impl:"),
        "got:\n{text}"
    );
    assert!(
        text.contains("## Features\n\n- `default`: std"),
        "got:\n{text}"
    );
    assert!(
        text.contains("## Dependencies\n\n- `serde` `^1.0.194`"),
        "got:\n{text}"
    );
    assert!(
        text.contains("offline `cargo metadata` could not resolve the dependencies"),
        "got:\n{text}"
    );
    assert_eq!(resp["result"]["structuredContent"]["tree"], Value::Null);
    assert_eq!(resp["result"]["structuredContent"]["crate"], "semver");
    assert_eq!(resp["result"]["structuredContent"]["version"], "1.0.28");
    assert!(
        resp["result"]["structuredContent"]["structure"]
            .as_str()
            .is_some_and(|s| s.contains("pub struct semver::Version"))
    );

    // 3. Invalid focus path returns a real MCP tool error (isError: true).
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "crate_overview",
                "arguments": {
                    "crate": "semver",
                    "sections": ["structure"],
                    "focus": "semver::::Bad"
                }
            }
        }),
    );
    let err_resp = read_json_line(&mut stdout);
    assert_eq!(err_resp["result"]["isError"], true);

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "server exited with {status}");
}

#[tokio::test]
#[ignore = "requires network access to crates.io and docs.rs"]
async fn live_docs_rs_crate_overview_clap() {
    let dir = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let source = DocsRsClient::new().unwrap();

    let (out, _) = crate_overview(
        &cache,
        &source,
        CrateOverviewParams {
            crate_name: "clap".to_owned(),
            version: Some("4.6.10".to_owned()),
            sections: Some(vec![
                OverviewSection::Structure,
                OverviewSection::Features,
                OverviewSection::Deps,
            ]),
            max_depth: Some(2),
            focus: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        },
    )
    .await
    .expect("clap overview should succeed");

    assert!(out.contains("# clap 4.6.10"), "got:\n{out}");
    assert!(out.contains("pub mod clap"), "got:\n{out}");
    assert!(out.contains("pub use clap_builder::*"), "got:\n{out}");
    assert!(out.contains("- `derive`: dep:clap_derive"), "got:\n{out}");
    assert!(out.contains("- `clap_builder`"), "got:\n{out}");

    // Warm focused call should be fast and offline.
    let t0 = Instant::now();
    let (focused, _) = crate_overview(
        &cache,
        &source,
        CrateOverviewParams {
            crate_name: "clap".to_owned(),
            version: Some("4.6.10".to_owned()),
            sections: Some(vec![OverviewSection::Structure]),
            max_depth: Some(1),
            focus: Some("clap::_derive".to_owned()),
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        },
    )
    .await
    .unwrap();
    assert!(focused.contains("pub mod clap::_derive"), "got:\n{focused}");
    assert!(focused.contains("pub mod _tutorial"), "got:\n{focused}");
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert!(
        elapsed_ms < 50.0,
        "warm clap structure took {elapsed_ms:.2} ms"
    );
}

#[tokio::test]
async fn explicit_registry_source_uses_source_crate_for_load_and_labels() {
    let dir = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let source = DocsRsClient::new().unwrap();

    let name: CrateName = "semver".parse().unwrap();
    let ver = CrateVersion::new(semver::Version::new(1, 0, 28));
    write_atomic(&cache.crate_json_path(&name, &ver), SEMVER_V61).unwrap();
    let slot_dir = cache
        .crate_json_path(&name, &ver)
        .parent()
        .unwrap()
        .to_path_buf();
    write_atomic(
        &slot_dir.join("metadata.json"),
        br#"{"features":"- `std`","deps":"*None.*","tree":null}"#,
    )
    .unwrap();

    let reg_source = SourceParam::Registry {
        crate_name: "semver".to_owned(),
        version: Some("1.0.28".to_owned()),
    };

    let (md, data) = crate_overview(
        &cache,
        &source,
        CrateOverviewParams {
            crate_name: "other_crate".to_owned(),
            version: None,
            sections: Some(vec![OverviewSection::Structure, OverviewSection::Features]),
            max_depth: Some(1),
            focus: None,
            source: Some(reg_source.clone()),
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        },
    )
    .await
    .expect("explicit registry source should load semver, not other_crate");
    assert!(md.starts_with("# semver 1.0.28\n"), "got:\n{md}");
    assert_eq!(data.crate_name, "semver");
    assert_eq!(data.version, "1.0.28");
    assert!(md.contains("pub struct Version"), "got:\n{md}");
    assert!(md.contains("- `std`"), "got:\n{md}");

    let server = McpServer::new(cache, source);
    let mut p = get_item_params("other_crate", "Version");
    p.include = Some(vec![IncludeSection::Signature]);
    p.source = Some(reg_source);
    let item_md = server
        .lookup_item(p)
        .await
        .expect("lookup_item should resolve explicit registry crate");
    assert!(
        item_md.contains("semver 1.0.28") && item_md.contains("semver::Version"),
        "expected semver label, got:\n{item_md}"
    );
    assert!(
        !item_md.contains("other_crate"),
        "output leaked outer crate name:\n{item_md}"
    );
}

#[tokio::test]
async fn registry_slot_with_source_json_renders_dependency_tree_offline() {
    let dir = TempDir::new().unwrap();
    let reg_src = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let source = DocsRsClient::new().unwrap();

    write_multi_target_local_crate(reg_src.path());

    // Seed a registry slot with `source.json` pointing to `reg_src` (the exact layout
    // `cache_crate` writes when Cargo already has the crate unpacked in `$CARGO_HOME`).
    let name: CrateName = "multi-app".parse().unwrap();
    let ver = CrateVersion::new("0.1.0".parse().unwrap());
    let json_path = cache.crate_json_path(&name, &ver);
    write_atomic(&json_path, nested_fixture_json()).unwrap();
    let slot_dir = json_path.parent().unwrap();
    write_atomic(
        &slot_dir.join("source.json"),
        serde_json::json!({
            "crate_name": "multi-app",
            "version": "0.1.0",
            "origin": { "kind": "docs_rs" },
            "source_path": reg_src.path(),
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();

    let (md, data) = crate_overview(
        &cache,
        &source,
        CrateOverviewParams {
            crate_name: "multi-app".to_owned(),
            version: Some("0.1.0".to_owned()),
            sections: Some(vec![OverviewSection::Tree]),
            max_depth: None,
            focus: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        },
    )
    .await
    .expect("registry slot with source.json source_path must render tree offline");

    assert!(
        data.tree.is_some(),
        "expected dependency tree for registry slot with local source_path, got:\n{md}"
    );
    assert!(
        md.contains("multi-app 0.1.0\n  helper-a 0.1.0\n    shared 0.2.0\n      leaf 0.3.0"),
        "got:\n{md}"
    );
    assert!(
        !reg_src.path().join("Cargo.lock").exists(),
        "must never write Cargo.lock into external registry source dir"
    );
}

/// Seeds registry docs for `name` 0.1.0 and returns its slot directory.
fn seed_registry_docs(cache: &DocsCache, name: &str) -> std::path::PathBuf {
    let name: CrateName = name.parse().unwrap();
    let json_path = cache.crate_json_path(&name, &CrateVersion::new("0.1.0".parse().unwrap()));
    write_atomic(&json_path, nested_fixture_json()).unwrap();
    json_path.parent().unwrap().to_path_buf()
}

fn call_overview(cache_dir: &Path, cargo_home: &Path, params: &Value) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir)
        .env("CARGO_HOME", cargo_home)
        .args(["call", "crate_overview", "--params"])
        .arg(params.to_string())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn tree_runs_cargo_metadata_after_cached_sparse_index_metadata() {
    let cache_dir = TempDir::new().unwrap();
    let cargo_home = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let registry_src = cargo_home
        .path()
        .join("registry/src/index.crates.io-6f17d22bba15001f");
    // `tree-ok` resolves offline; `tree-fail` has a dev-dependency that cannot.
    for (name, extra) in [
        ("tree-ok", ""),
        (
            "tree-fail",
            "[dev-dependencies]\nunresolvable-offline-dep-xyz = \"99.9.9\"\n",
        ),
    ] {
        let src = registry_src.join(format!("{name}-0.1.0"));
        fs::create_dir_all(src.join("src")).unwrap();
        fs::write(
            src.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{extra}"
            ),
        )
        .unwrap();
        fs::write(src.join("src/lib.rs"), "").unwrap();
        // Sparse-index metadata from a `features` call, written before any tree request.
        write_atomic(
            &seed_registry_docs(&cache, name).join("metadata.json"),
            br#"{"features":"- `default`","deps":"*None.*","tree":null}"#,
        )
        .unwrap();
    }
    let params = |name: &str, section: &str| json!({ "crate": name, "version": "0.1.0", "sections": [section] });

    let features = call_overview(
        cache_dir.path(),
        cargo_home.path(),
        &params("tree-ok", "features"),
    );
    assert!(features.contains("- `default`"), "got:\n{features}");
    let tree = call_overview(
        cache_dir.path(),
        cargo_home.path(),
        &params("tree-ok", "tree"),
    );
    assert!(tree.contains("```text\ntree-ok 0.1.0\n```"), "got:\n{tree}");

    let failed = call_overview(
        cache_dir.path(),
        cargo_home.path(),
        &params("tree-fail", "tree"),
    );
    assert!(failed.contains("Unavailable"), "got:\n{failed}");
    let fail_dir = cache.slot_dir(&CacheSlot::registry(
        "tree-fail".parse().unwrap(),
        CrateVersion::new("0.1.0".parse().unwrap()),
    ));
    let stored: Value =
        serde_json::from_slice(&fs::read(fail_dir.join("metadata.json")).unwrap()).unwrap();
    assert_eq!(stored["local_metadata"], "unavailable");
    assert_eq!(stored["features"], "- `default`");
}

#[tokio::test]
async fn tree_fetches_registry_source_only_when_missing_and_retries_failures() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let archive = |name: &str| {
        let manifest =
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
        crate_archive(
            &format!("{name}-0.1.0"),
            &[("Cargo.toml", &manifest), ("src/lib.rs", "")],
        )
    };
    let index_line = |name: &str, bytes: &[u8]| {
        format!(
            r#"{{"name":"{name}","vers":"0.1.0","cksum":"{}","deps":[],"features":{{"default":[]}},"yanked":false}}"#,
            sha256_hex(bytes)
        )
    };
    let (fetch_archive, flaky_archive) = (archive("tree-fetch"), archive("tree-flaky"));
    let (fetch_index, flaky_index) = (
        index_line("tree-fetch", &fetch_archive),
        index_line("tree-flaky", &flaky_archive),
    );
    let local_archive = archive("tree-local");
    let local_index = index_line("tree-local", &local_archive);
    // `tree-flaky` answers HTTP 500 for its archive until the test flips this flag.
    let flaky_up = Arc::new(AtomicBool::new(false));
    let up = Arc::clone(&flaky_up);
    let server = MockHttp::start(
        move |path| match path.rsplit('/').next().unwrap_or_default() {
            "tree-fetch" => response("200 OK", fetch_index.as_bytes()),
            "tree-flaky" => response("200 OK", flaky_index.as_bytes()),
            "tree-local" => response("200 OK", local_index.as_bytes()),
            "tree-fetch-0.1.0.crate" => response("200 OK", &fetch_archive),
            "tree-local-0.1.0.crate" => response("200 OK", &local_archive),
            "tree-flaky-0.1.0.crate" if up.load(Ordering::SeqCst) => {
                response("200 OK", &flaky_archive)
            }
            _ => response("500 Internal Server Error", b""),
        },
    );

    let cache_dir = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    seed_registry_docs(&cache, "tree-fetch");
    let flaky_dir = seed_registry_docs(&cache, "tree-flaky");
    // `tree-local` records a local manifest in `source.json`, so it needs no archive.
    let local_src = TempDir::new().unwrap();
    fs::create_dir_all(local_src.path().join("src")).unwrap();
    fs::write(
        local_src.path().join("Cargo.toml"),
        "[package]\nname = \"tree-local\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(local_src.path().join("src/lib.rs"), "").unwrap();
    let local_dir = seed_registry_docs(&cache, "tree-local");
    let local_meta = json!({
        "crate_name": "tree-local",
        "version": "0.1.0",
        "origin": { "kind": "docs_rs" },
        "source_path": local_src.path(),
    });
    write_atomic(
        &local_dir.join("source.json"),
        local_meta.to_string().as_bytes(),
    )
    .unwrap();
    let docs_rs = DocsRsClient::with_endpoints(Endpoints {
        index: server.url(),
        docs: server.url(),
        archive: server.url(),
    })
    .unwrap();
    let tree = |name: &str| {
        crate_overview(
            &cache,
            &docs_rs,
            CrateOverviewParams {
                crate_name: name.to_owned(),
                version: Some("0.1.0".to_owned()),
                sections: Some(vec![OverviewSection::Tree]),
                max_depth: None,
                focus: None,
                source: None,
                member: None,
                features: None,
                no_default_features: None,
                all_features: None,
            },
        )
    };

    let (_, fetched) = tree("tree-fetch").await.unwrap();
    assert_eq!(fetched.tree.as_deref(), Some("tree-fetch 0.1.0"));

    let (_, local) = tree("tree-local").await.unwrap();
    assert_eq!(local.tree.as_deref(), Some("tree-local 0.1.0"));
    assert!(
        !local_dir.join("source").exists(),
        "a recorded manifest must not trigger an archive download"
    );

    let (md, failed) = tree("tree-flaky").await.unwrap();
    assert_eq!(failed.tree, None);
    assert!(md.contains("HTTP 500"), "got:\n{md}");
    let stored: Value =
        serde_json::from_slice(&fs::read(flaky_dir.join("metadata.json")).unwrap()).unwrap();
    assert_eq!(stored["local_metadata"], "not_tried");

    flaky_up.store(true, Ordering::SeqCst);
    let (_, retried) = tree("tree-flaky").await.unwrap();
    assert_eq!(retried.tree.as_deref(), Some("tree-flaky 0.1.0"));
}

#[tokio::test]
async fn workspace_members_get_their_own_overview_metadata() {
    let dir = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let write = |rel: &str, body: &str| {
        let path = ws.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"ws-a\", \"ws-b\"]\nresolver = \"3\"\n",
    );
    for member in ["ws-a", "ws-b"] {
        let feature = member.replace('-', "_");
        write(
            &format!("{member}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{member}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\n{feature} = []\n"
            ),
        );
        write(&format!("{member}/src/lib.rs"), "");
    }
    let root = fs::canonicalize(ws.path()).unwrap();
    let slot = CacheSlot::path(&root);
    for member in ["ws-a", "ws-b"] {
        let docs = cache.slot_variant_json_path(&slot, Some(member), None);
        write_atomic(&docs, nested_fixture_json()).unwrap();
    }
    let meta = json!({
        "crate_name": "ws-a",
        "version": "0.1.0",
        "origin": { "kind": "local_path", "path": root },
        "source_path": root,
        "workspace_members": ["ws-a", "ws-b"],
    });
    write_atomic(
        &cache.slot_dir(&slot).join("source.json"),
        meta.to_string().as_bytes(),
    )
    .unwrap();
    let source = DocsRsClient::new().unwrap();
    let features = |crate_name: &str, member: Option<&str>| {
        crate_overview(
            &cache,
            &source,
            CrateOverviewParams {
                crate_name: crate_name.to_owned(),
                version: None,
                sections: Some(vec![OverviewSection::Features]),
                max_depth: None,
                focus: None,
                source: Some(SourceParam::Path {
                    path: root.display().to_string(),
                    crate_name: None,
                }),
                member: member.map(str::to_owned),
                features: None,
                no_default_features: None,
                all_features: None,
            },
        )
    };

    // The member names the package, even when `crate` names another one, and implicit
    // member reads (`member: None`) and `-`/`_` member spellings succeed on a workspace root.
    let (_, mismatched) = features("ws-a", Some("ws-b")).await.unwrap();
    let (_, a) = features("ws-a", Some("ws-a")).await.unwrap();
    let (_, b) = features("ws-b", Some("ws-b")).await.unwrap();
    let (_, implicit_b) = features("ws-b", None).await.unwrap();
    let (_, implicit_under) = features("ws_b", None).await.unwrap();
    let (_, explicit_under) = features("ws-a", Some("ws_b")).await.unwrap();
    assert_eq!(mismatched.features.as_deref(), Some("- `ws_b`"));
    assert_eq!(a.features.as_deref(), Some("- `ws_a`"));
    assert_eq!(b.features.as_deref(), Some("- `ws_b`"));
    assert_eq!(implicit_b.features.as_deref(), Some("- `ws_b`"));
    assert_eq!(implicit_under.features.as_deref(), Some("- `ws_b`"));
    assert_eq!(explicit_under.features.as_deref(), Some("- `ws_b`"));
}

#[tokio::test]
async fn features_fall_back_to_sparse_index_through_docs_rs_client() {
    let index_line =
        r#"{"name":"demo","vers":"0.1.0","deps":[],"features":{"default":["std"],"std":[]}}"#;
    let server = MockHttp::start(move |path| match path {
        "/de/mo/demo" => response("200 OK", index_line.as_bytes()),
        "/go/ne/gone" => response("404 Not Found", b""),
        // Announces more than the 32 MiB sparse-index cap.
        "/hu/ge/huge" => {
            b"HTTP/1.1 200 OK\r\nContent-Length: 1073741824\r\nConnection: close\r\n\r\nhello"
                .to_vec()
        }
        _ => response("500 Internal Server Error", b""),
    });
    let source = DocsRsClient::with_endpoints(Endpoints {
        index: server.url(),
        docs: server.url(),
        archive: server.url(),
    })
    .unwrap();

    // Each call uses a fresh registry slot with cached docs and no local source or metadata.
    async fn features(source: &DocsRsClient, crate_name: &str) -> (Result<String, String>, bool) {
        let dir = TempDir::new().unwrap();
        let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
        let slot_dir = seed_registry_docs(&cache, crate_name);
        let res = crate_overview(
            &cache,
            source,
            CrateOverviewParams {
                crate_name: crate_name.to_owned(),
                version: Some("0.1.0".to_owned()),
                sections: Some(vec![OverviewSection::Features]),
                max_depth: None,
                focus: None,
                source: None,
                member: None,
                features: None,
                no_default_features: None,
                all_features: None,
            },
        )
        .await
        .map(|(md, _)| md);
        (res, slot_dir.join("metadata.json").is_file())
    }

    let (ok, stored) = features(&source, "demo").await;
    assert_eq!(
        ok.unwrap(),
        "# demo 0.1.0\n\n## Features\n\n- `default`: std\n- `std`"
    );
    assert!(stored);

    let (not_found, stored) = features(&source, "gone").await;
    assert_eq!(
        not_found.unwrap_err(),
        "crate `gone` was not found on crates.io"
    );
    assert!(!stored);

    let (too_large, stored) = features(&source, "huge").await;
    let too_large = too_large.unwrap_err();
    assert!(
        too_large.ends_with("exceeded 33554432 bytes"),
        "{too_large}"
    );
    assert!(!stored);
}

#[tokio::test]
async fn targeted_workspace_member_slot_rejects_sibling_and_allows_lib_name_or_override() {
    let dir = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let write = |rel: &str, body: &str| {
        let path = ws.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"ws-x\", \"ws-y\"]\nresolver = \"3\"\n",
    );
    write(
        "ws-x/Cargo.toml",
        "[package]\nname = \"ws-x\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [lib]\nname = \"custom_x_lib\"\n\
         [features]\nfeat_x = []\n",
    );
    write("ws-x/src/lib.rs", "pub struct FromX;\n");
    write(
        "ws-y/Cargo.toml",
        "[package]\nname = \"ws-y\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [features]\nfeat_y = []\n",
    );
    write("ws-y/src/lib.rs", "pub struct FromY;\n");

    let ws_root = fs::canonicalize(ws.path()).unwrap();
    let x_dir = ws_root.join("ws-x");
    let x_slot = CacheSlot::path(&x_dir);
    let x_docs = br#"{
        "root": 0,
        "format_version": 61,
        "index": {
            "0": { "id": 0, "name": "custom_x_lib", "visibility": "public", "inner": { "module": { "items": [1] } } },
            "1": { "id": 1, "name": "FromX", "visibility": "public", "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [] } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["custom_x_lib"] },
            "1": { "crate_id": 0, "path": ["custom_x_lib", "FromX"] }
        }
    }"#;
    write_atomic(&cache.slot_variant_json_path(&x_slot, None, None), x_docs).unwrap();

    // Seed `source.json` recording package `ws-x` and its custom lib target `custom_x_lib`.
    let write_source_meta =
        |crate_name: &str, package_name: Option<&str>, lib_name: Option<&str>| {
            let mut meta = json!({
                "crate_name": crate_name,
                "version": "0.1.0",
                "origin": { "kind": "local_path", "path": x_dir },
                "source_path": ws_root,
            });
            if let Some(pkg) = package_name {
                meta["package_name"] = json!(pkg);
            }
            if let Some(lib) = lib_name {
                meta["lib_name"] = json!(lib);
            }
            write_atomic(
                &cache.slot_dir(&x_slot).join("source.json"),
                meta.to_string().as_bytes(),
            )
            .unwrap();
        };
    write_source_meta("ws-x", Some("ws-x"), Some("custom_x_lib"));

    let source = DocsRsClient::new().unwrap();
    let call = |crate_name: &str| {
        crate_overview(
            &cache,
            &source,
            CrateOverviewParams {
                crate_name: crate_name.to_owned(),
                version: None,
                sections: Some(vec![OverviewSection::Structure, OverviewSection::Features]),
                max_depth: None,
                focus: None,
                source: Some(SourceParam::Path {
                    path: x_dir.display().to_string(),
                    crate_name: None,
                }),
                member: None,
                features: None,
                no_default_features: None,
                all_features: None,
            },
        )
    };

    // 1. Reading with sibling (`ws-y`, `ws_y`) OR unrelated (`anything_else`) names must fail
    // and must NOT write metadata.json.
    for other in ["ws-y", "ws_y", "anything_else"] {
        let err = call(other)
            .await
            .expect_err("reading non-matching crate from ws-x slot must error");
        assert!(
            err.contains("ws-x") && err.contains(other),
            "expected clear mismatch error, got: {err}"
        );
        assert!(
            !cache.slot_dir(&x_slot).join("metadata.json").exists(),
            "rejected read must not store metadata.json"
        );
    }

    // 1b. Passing an explicit uncached sibling `member` with `sections: ["features"]` (no
    // `Structure`) must also fail and must not write a phantom `members/<m>/metadata.json`.
    for sibling in ["ws-y", "ws_y"] {
        let err = crate_overview(
            &cache,
            &source,
            CrateOverviewParams {
                crate_name: "ws-x".to_owned(),
                version: None,
                sections: Some(vec![OverviewSection::Features]),
                max_depth: None,
                focus: None,
                source: Some(SourceParam::Path {
                    path: x_dir.display().to_string(),
                    crate_name: None,
                }),
                member: Some(sibling.to_owned()),
                features: None,
                no_default_features: None,
                all_features: None,
            },
        )
        .await
        .expect_err("explicit uncached sibling member on ws-x slot must error");
        assert!(
            err.contains(sibling),
            "expected clear member error, got: {err}"
        );
        assert!(
            !cache.slot_dir(&x_slot).join("members").exists(),
            "rejected member read must not create phantom members/metadata.json"
        );
    }

    // 2. Reading with the crate's custom lib name (`custom_x_lib`) still works and uses `ws-x`
    // from source.json for features.
    let (_, by_lib) = call("custom_x_lib")
        .await
        .expect("reading by custom lib name must succeed");
    assert!(
        by_lib.structure.as_deref().unwrap().contains("FromX"),
        "got: {:?}",
        by_lib.structure
    );
    assert_eq!(by_lib.features.as_deref(), Some("- `feat_x`"));

    // 3. Reading `ws-x` shows `ws-x`'s own structure and features, never `ws-y`'s.
    let (_, by_pkg) = call("ws-x").await.unwrap();
    assert!(by_pkg.structure.as_deref().unwrap().contains("FromX"));
    assert_eq!(by_pkg.features.as_deref(), Some("- `feat_x`"));

    // 4. A 1.0.0 slot poisoned with `ws-y`'s features in `metadata.json` (lacking `package_name`
    // in both `source.json` and `metadata.json`) heals when reading `ws-x`, rejects `ws-y` and
    // `anything_else`, and persists `package_name: "ws-x"` so later reads stay cached.
    write_source_meta("ws-x", None, None);
    write_atomic(
        &cache.slot_dir(&x_slot).join("metadata.json"),
        br#"{"features":"- `feat_y`","deps":"*(none)*","tree":"ws-y 0.1.0"}"#,
    )
    .unwrap();
    for other in ["ws-y", "anything_else"] {
        let err_legacy = call(other)
            .await
            .expect_err("non-matching read against poisoned 1.0.0 slot must error");
        assert!(
            err_legacy.contains("ws-x") && err_legacy.contains(other),
            "got: {err_legacy}"
        );
    }
    let (_, healed) = call("ws-x")
        .await
        .expect("reading ws-x must heal poisoned 1.0.0 metadata.json");
    assert_eq!(healed.features.as_deref(), Some("- `feat_x`"));
    let healed_disk: Value =
        serde_json::from_slice(&fs::read(cache.slot_dir(&x_slot).join("metadata.json")).unwrap())
            .unwrap();
    assert_eq!(healed_disk["package_name"], "ws-x");

    // 5. When `source.json` records a `crate` override (`custom-alias`) alongside `package_name`
    // and `lib_name`, `custom-alias`, `ws-x`, and `custom_x_lib` all serve `ws-x`'s features
    // while `ws-y` and `anything_else` are rejected (even after corrupting Cargo.toml).
    let _ = fs::remove_file(cache.slot_dir(&x_slot).join("metadata.json"));
    write_source_meta("custom-alias", Some("ws-x"), Some("custom_x_lib"));
    for other in ["ws-y", "anything_else"] {
        let err_alias = call(other)
            .await
            .expect_err("non-matching read on custom-alias slot must error");
        assert!(
            err_alias.contains("ws-x") && err_alias.contains(other),
            "got: {err_alias}"
        );
    }
    let (_, by_override) = call("custom-alias")
        .await
        .expect("crate override alias works and uses recorded package_name");
    assert_eq!(by_override.features.as_deref(), Some("- `feat_x`"));
    // Corrupt workspace Cargo.toml: cached `metadata.json` still serves `ws-x` and `custom_x_lib`
    // without re-running `cargo metadata`, and `source.json` still rejects `ws-y`.
    fs::write(ws_root.join("Cargo.toml"), "invalid = [").unwrap();
    let err_cached_only = call("ws-y")
        .await
        .expect_err("cached slot must still block sibling without re-running cargo metadata");
    assert!(
        err_cached_only.contains("ws-x") && err_cached_only.contains("ws-y"),
        "got: {err_cached_only}"
    );
    let (_, cached_pkg) = call("ws-x")
        .await
        .expect("cached metadata.json serves ws-x without re-running cargo metadata");
    assert_eq!(cached_pkg.features.as_deref(), Some("- `feat_x`"));
    let (_, cached_lib) = call("custom_x_lib")
        .await
        .expect("cached metadata.json serves lib name without re-running cargo metadata");
    assert_eq!(cached_lib.features.as_deref(), Some("- `feat_x`"));
}

#[tokio::test]
async fn single_package_local_crate_custom_lib_name_converges_in_one_metadata_run() {
    let dir = TempDir::new().unwrap();
    let single = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let source = DocsRsClient::new().unwrap();
    fs::create_dir_all(single.path().join("src")).unwrap();
    fs::write(
        single.path().join("Cargo.toml"),
        "[package]\nname = \"solo-pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [lib]\nname = \"solo_lib\"\n[features]\nsolo_feat = []\n",
    )
    .unwrap();
    fs::write(single.path().join("src/lib.rs"), "pub struct Solo;\n").unwrap();
    let single_root = fs::canonicalize(single.path()).unwrap();
    let single_slot = CacheSlot::path(&single_root);
    write_atomic(
        &cache.slot_variant_json_path(&single_slot, None, None),
        nested_fixture_json(),
    )
    .unwrap();
    write_atomic(
        &cache.slot_dir(&single_slot).join("source.json"),
        json!({
            "crate_name": "solo-pkg",
            "package_name": "solo-pkg",
            "lib_name": "solo_lib",
            "version": "0.1.0",
            "origin": { "kind": "local_path", "path": single_root },
            "source_path": single_root,
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let call_solo = || {
        crate_overview(
            &cache,
            &source,
            CrateOverviewParams {
                crate_name: "solo_lib".to_owned(),
                version: None,
                sections: Some(vec![OverviewSection::Features]),
                max_depth: None,
                focus: None,
                source: Some(SourceParam::Path {
                    path: single_root.display().to_string(),
                    crate_name: None,
                }),
                member: None,
                features: None,
                no_default_features: None,
                all_features: None,
            },
        )
    };
    assert_eq!(
        call_solo().await.unwrap().1.features.as_deref(),
        Some("- `solo_feat`")
    );
    // Corrupt Cargo.toml (keeping the file present so `local_manifest_in` returns `Some`):
    // the second call succeeds only if `needs_sibling_verify` converged to `false`.
    fs::write(single_root.join("Cargo.toml"), "invalid = [").unwrap();
    assert_eq!(
        call_solo().await.unwrap().1.features.as_deref(),
        Some("- `solo_feat`")
    );
}

#[tokio::test]
async fn git_slot_with_crate_override_uses_recorded_package_name() {
    let dir = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let source = DocsRsClient::new().unwrap();
    let url = "https://example.com/solo-pkg.git";
    let slot = CacheSlot::git(url, "deadbeef1234".into());
    let slot_dir = cache.slot_dir(&slot);
    write_atomic(
        &cache.slot_variant_json_path(&slot, None, None),
        nested_fixture_json(),
    )
    .unwrap();
    fs::create_dir_all(slot_dir.join("source/src")).unwrap();
    fs::write(
        slot_dir.join("source/Cargo.toml"),
        "[package]\nname = \"solo-pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [features]\ngit_feat = []\n",
    )
    .unwrap();
    fs::write(slot_dir.join("source/src/lib.rs"), "pub struct Solo;\n").unwrap();
    write_atomic(
        &slot_dir.join("source.json"),
        json!({
            "crate_name": "custom-alias",
            "package_name": "solo-pkg",
            "version": "0.1.0+git.deadbeef1234",
            "origin": {
                "kind": "git",
                "url": url,
                "reference": "HEAD",
                "commit": "deadbeef1234"
            },
            "source_path": slot_dir.join("source"),
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();

    let (_, data) = crate_overview(
        &cache,
        &source,
        CrateOverviewParams {
            crate_name: "custom-alias".to_owned(),
            version: None,
            sections: Some(vec![OverviewSection::Features]),
            max_depth: None,
            focus: None,
            source: Some(SourceParam::Git {
                url: url.to_owned(),
                branch: None,
                tag: None,
                rev: None,
                crate_name: None,
            }),
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        },
    )
    .await
    .expect("Git slot with crate override must use recorded package_name");
    assert_eq!(data.features.as_deref(), Some("- `git_feat`"));
}

#[tokio::test]
async fn legacy_1_0_0_slot_backfills_package_and_lib_name_on_first_read() {
    use rust_docs_mcp::mcp::McpServer;

    let dir = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let source = DocsRsClient::new().unwrap();
    let write = |rel: &str, body: &str| {
        let path = ws.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"ws-x\", \"ws-y\"]\nresolver = \"3\"\n",
    );
    write(
        "ws-x/Cargo.toml",
        "[package]\nname = \"ws-x\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [lib]\nname = \"custom_x_lib\"\n[features]\nfeat_x = []\n",
    );
    write("ws-x/src/lib.rs", "pub struct FromX;\n");
    write(
        "ws-y/Cargo.toml",
        "[package]\nname = \"ws-y\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [features]\nfeat_y = []\n",
    );
    write("ws-y/src/lib.rs", "pub struct FromY;\n");

    let ws_root = fs::canonicalize(ws.path()).unwrap();
    let x_dir = ws_root.join("ws-x");
    let x_slot = CacheSlot::path(&x_dir);
    let x_docs = br#"{
        "root": 0,
        "format_version": 61,
        "index": {
            "0": { "id": 0, "name": "custom_x_lib", "visibility": "public", "inner": { "module": { "items": [1] } } },
            "1": { "id": 1, "name": "FromX", "visibility": "public", "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [] } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["custom_x_lib"] },
            "1": { "crate_id": 0, "path": ["custom_x_lib", "FromX"] }
        }
    }"#;
    write_atomic(&cache.slot_variant_json_path(&x_slot, None, None), x_docs).unwrap();
    let source_json_path = cache.slot_dir(&x_slot).join("source.json");
    let seed_1_0_0 = || {
        write_atomic(
            &source_json_path,
            json!({
                "crate_name": "custom-alias",
                "version": "0.1.0",
                "origin": { "kind": "local_path", "path": x_dir },
                "source_path": ws_root,
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    };
    let overview = |crate_name: &str| {
        crate_overview(
            &cache,
            &source,
            CrateOverviewParams {
                crate_name: crate_name.to_owned(),
                version: None,
                sections: Some(vec![OverviewSection::Structure, OverviewSection::Features]),
                max_depth: None,
                focus: None,
                source: Some(SourceParam::Path {
                    path: x_dir.display().to_string(),
                    crate_name: None,
                }),
                member: None,
                features: None,
                no_default_features: None,
                all_features: None,
            },
        )
    };

    // 1. Fresh 1.0.0 slot (override `custom-alias`, no `package_name`/`lib_name`) read by package name.
    seed_1_0_0();
    let (_, by_pkg) = overview("ws-x")
        .await
        .expect("1.0.0 override slot must accept its real package name");
    assert_eq!(by_pkg.features.as_deref(), Some("- `feat_x`"));
    let disk: Value = serde_json::from_slice(&fs::read(&source_json_path).unwrap()).unwrap();
    assert_eq!(disk["package_name"], "ws-x");
    assert_eq!(disk["lib_name"], "custom_x_lib");

    // 2. Fresh 1.0.0 slot read by custom lib name via `search_items`.
    seed_1_0_0();
    let server = McpServer::new(
        DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        source.clone(),
    );
    let search_out = rust_docs_mcp::cli::call_tool(
        server,
        "search_items",
        &json!({
            "crate": "custom_x_lib",
            "query": "FromX",
            "source": { "type": "path", "path": x_dir.display().to_string() }
        })
        .to_string(),
    )
    .await
    .expect("1.0.0 slot must accept its custom lib name in search_items");
    assert!(search_out.contains("FromX"), "got: {search_out}");

    // 3. Override name still works and sibling is still rejected.
    let (_, by_override) = overview("custom-alias")
        .await
        .expect("1.0.0 slot must still accept its override name");
    assert_eq!(by_override.features.as_deref(), Some("- `feat_x`"));
    let err = overview("ws-y")
        .await
        .expect_err("sibling must still be rejected on 1.0.0 slot");
    assert!(err.contains("ws-x") && err.contains("ws-y"), "got: {err}");

    // 4. A 1.0.0-shaped slot whose manifest no longer parses still serves its cached `features`
    // block when the forced metadata refresh fails.
    write_atomic(
        &source_json_path,
        json!({
            "crate_name": "ws-x",
            "version": "0.1.0",
            "origin": { "kind": "local_path", "path": x_dir },
            "source_path": ws_root,
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    write_atomic(
        &cache.slot_dir(&x_slot).join("metadata.json"),
        br#"{"features":"- `cached_1_0_0`","deps":"*(none)*","tree":"ws-x 0.1.0"}"#,
    )
    .unwrap();
    fs::write(ws_root.join("Cargo.toml"), "invalid = [").unwrap();
    let (_, fallback) = crate_overview(
        &cache,
        &source,
        CrateOverviewParams {
            crate_name: "ws-x".into(),
            version: None,
            sections: Some(vec![OverviewSection::Features]),
            max_depth: None,
            focus: None,
            source: Some(SourceParam::Path {
                path: x_dir.display().to_string(),
                crate_name: None,
            }),
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        },
    )
    .await
    .expect("broken manifest on 1.0.0 slot must fall back to cached metadata.json");
    assert_eq!(fallback.features.as_deref(), Some("- `cached_1_0_0`"));
}
