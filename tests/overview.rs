//! Offline and integration tests for `crate_overview`: structure tree, `max_depth`,
//! `focus`, features, direct deps, local multi-target `cargo metadata` trees, and
//! MCP stdio registration.

use rust_docs_mcp::cache::{DEFAULT_LRU_CAPACITY, DocsCache, write_atomic};
use rust_docs_mcp::cache_tools::SourceParam;
use rust_docs_mcp::docs_rs::DocsRsClient;
use rust_docs_mcp::domain::{CrateName, CrateVersion, ItemPath};
use rust_docs_mcp::mcp::{GetItemParams, McpServer};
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

fn send_json(stdin: &mut impl std::io::Write, msg: &Value) {
    let line = serde_json::to_string(msg).unwrap();
    writeln!(stdin, "{line}").unwrap();
    stdin.flush().unwrap();
}

fn read_json_line(reader: &mut impl std::io::BufRead) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap();
    assert!(n > 0, "unexpected EOF from MCP server stdout");
    serde_json::from_str(&line).unwrap_or_else(|err| panic!("invalid JSON `{line}`: {err}"))
}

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
    // Seed cached docs.rs-only metadata (tree: null).
    write_atomic(
        &json_path.parent().unwrap().join("metadata.json"),
        br#"{"features":"- `default`: std\n- `serde`: dep:serde\n- `std`","deps":"- `serde` `^1.0.194` [optional, no-default-features]","tree":null}"#,
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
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
        text.contains("Unavailable for docs.rs-only crates"),
        "got:\n{text}"
    );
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
    let item_md = server
        .lookup_item(GetItemParams {
            crate_name: "other_crate".to_owned(),
            version: None,
            path: Some("Version".to_owned()),
            items: None,
            include: Some(vec![IncludeSection::Signature]),
            context_lines: None,
            source: Some(reg_source),
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        })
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

#[tokio::test]
async fn features_fall_back_to_sparse_index_through_docs_rs_client() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let index_line =
        r#"{"name":"demo","vers":"0.1.0","deps":[],"features":{"default":["std"],"std":[]}}"#;
    let responses = [
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{index_line}",
            index_line.len()
        ),
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
        // Over the 32 MiB sparse-index cap.
        "HTTP/1.1 200 OK\r\nContent-Length: 1073741824\r\nConnection: close\r\n\r\nhello"
            .to_owned(),
    ];
    let server = std::thread::spawn(move || {
        responses.map(|resp| {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 2048];
            let n = stream.read(&mut req).unwrap();
            stream.write_all(resp.as_bytes()).unwrap();
            let req = String::from_utf8_lossy(&req[..n]).into_owned();
            req.lines().next().unwrap_or_default().to_owned()
        })
    });
    let base = format!("http://{addr}");
    let source = DocsRsClient::with_base_urls(base.clone(), base.clone(), base).unwrap();

    // Each call uses a fresh registry slot with cached docs and no local source or metadata.
    async fn features(source: &DocsRsClient) -> (Result<String, String>, bool) {
        let dir = TempDir::new().unwrap();
        let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
        let name: CrateName = "demo".parse().unwrap();
        let version = CrateVersion::new("0.1.0".parse().unwrap());
        let json_path = cache.crate_json_path(&name, &version);
        write_atomic(&json_path, nested_fixture_json()).unwrap();
        let res = crate_overview(
            &cache,
            source,
            CrateOverviewParams {
                crate_name: "demo".to_owned(),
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
        (res, json_path.with_file_name("metadata.json").is_file())
    }

    let (ok, stored) = features(&source).await;
    assert_eq!(
        ok.unwrap(),
        "# demo 0.1.0\n\n## Features\n\n- `default`: std\n- `std`"
    );
    assert!(stored);

    let (not_found, stored) = features(&source).await;
    assert_eq!(
        not_found.unwrap_err(),
        "crate `demo` was not found on crates.io"
    );
    assert!(!stored);

    let (too_large, stored) = features(&source).await;
    let too_large = too_large.unwrap_err();
    assert!(
        too_large.ends_with("exceeded 33554432 bytes"),
        "{too_large}"
    );
    assert!(!stored);

    assert_eq!(server.join().unwrap(), ["GET /de/mo/demo HTTP/1.1"; 3]);
}
