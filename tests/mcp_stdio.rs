//! End-to-end stdio MCP server and CLI `call` tests against offline fixtures,
//! plus `#[ignore]` live docs.rs checks.

use rust_docs_mcp::cache::{DEFAULT_LRU_CAPACITY, DocsCache, write_atomic};
use rust_docs_mcp::docs_rs::{DocsRsClient, SourceError};
use rust_docs_mcp::domain::{CrateName, CrateVersion};
use rust_docs_mcp::mcp::{GetItemParams, McpServer, ToolError};
use rust_docs_mcp::query::IncludeSection;
use rust_docs_mcp::rustdoc;
use serde_json::{Value, json};
use std::io::BufReader;
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::TempDir;

const SEMVER_V61: &[u8] = include_bytes!("fixtures/semver-1.0.28-v61.json.zst");

fn seed_semver_fixture(cache_root: &Path) {
    let cache = DocsCache::new(cache_root.to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name: CrateName = "semver".parse().unwrap();
    let version = CrateVersion::new("1.0.28".parse().unwrap());
    let json_bytes = rustdoc::decode_bytes(SEMVER_V61).unwrap();
    write_atomic(&cache.crate_json_path(&name, &version), &json_bytes).unwrap();
}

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

#[test]
fn mcp_stdio_get_item_and_errors_against_fixture() {
    let cache_dir = TempDir::new().unwrap();
    seed_semver_fixture(cache_dir.path());

    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn rust-docs-mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // 1. Initialize handshake.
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
    let init_resp = read_json_line(&mut stdout);
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "rust-docs-mcp");
    assert_eq!(init_resp["result"]["serverInfo"]["title"], "Rust Docs MCP");
    assert!(init_resp["result"]["instructions"].as_str().is_some());

    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    // 2. Verify tools/list metadata, title, and annotations.
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    );
    let list_resp = read_json_line(&mut stdout);
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert!(tools.len() >= 2);
    let tool = tools
        .iter()
        .find(|t| t["name"] == "get_item")
        .expect("get_item should be registered");
    assert_eq!(tool["name"], "get_item");
    assert_eq!(tool["title"], "Get Rust Item Documentation");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    assert_eq!(tool["annotations"]["destructiveHint"], false);
    assert_eq!(tool["annotations"]["idempotentHint"], true);
    assert_eq!(tool["annotations"]["openWorldHint"], true);

    // 3. Call get_item on a cached fixture (zero network).
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "get_item",
                "arguments": {
                    "crate": "semver",
                    "version": "1.0.28",
                    "path": "semver::Version",
                    "include": ["signature", "docs", "methods"]
                }
            }
        }),
    );
    let ok_resp = read_json_line(&mut stdout);
    assert_ne!(ok_resp["result"]["isError"], true);
    let text = ok_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("# semver::Version"), "got:\n{text}");
    assert!(text.contains("```rust\npub struct Version"), "got:\n{text}");
    assert!(text.contains("## Docs"), "got:\n{text}");
    assert!(text.contains("## Methods"), "got:\n{text}");
    assert!(text.contains("pub fn parse("), "got:\n{text}");

    // 4. Missing item produces a real MCP tool error (`isError: true`).
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "get_item",
                "arguments": {
                    "crate": "semver",
                    "version": "1.0.28",
                    "path": "semver::DoesNotExist"
                }
            }
        }),
    );
    let miss_resp = read_json_line(&mut stdout);
    assert_eq!(miss_resp["result"]["isError"], true);
    let err_text = miss_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(err_text.contains("not found"), "got:\n{err_text}");

    // 5. Invalid domain input produces a real MCP tool error (`isError: true`).
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "get_item",
                "arguments": {
                    "crate": "../escape",
                    "version": "1.0.28",
                    "path": "foo"
                }
            }
        }),
    );
    let bad_resp = read_json_line(&mut stdout);
    assert_eq!(bad_resp["result"]["isError"], true);

    // 6. Omitted version ("latest") and empty `include: []` work offline and omit all sections.
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "get_item",
                "arguments": {
                    "crate": "semver",
                    "path": "Version",
                    "include": []
                }
            }
        }),
    );
    let empty_inc_resp = read_json_line(&mut stdout);
    assert_ne!(empty_inc_resp["result"]["isError"], true);
    let header_only = empty_inc_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        header_only.contains("# semver::Version"),
        "got:\n{header_only}"
    );
    assert!(!header_only.contains("```rust"), "got:\n{header_only}");
    assert!(!header_only.contains("## Docs"), "got:\n{header_only}");
    assert!(!header_only.contains("## Methods"), "got:\n{header_only}");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "server exited with {status}");
}

#[test]
fn cli_call_get_item_works_offline_on_fixture() {
    let cache_dir = TempDir::new().unwrap();
    seed_semver_fixture(cache_dir.path());

    let output = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .arg("call")
        .arg("get_item")
        .arg("--params")
        .arg(r#"{"crate":"semver","version":"^1.0","path":"semver::Op","include":["signature"]}"#)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("pub enum Op"));
    assert!(stdout.contains("Wildcard"));

    let fail = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .arg("call")
        .arg("get_item")
        .arg("--params")
        .arg(r#"{"crate":"semver","version":"1.0.28","path":"semver::Missing"}"#)
        .output()
        .unwrap();
    assert!(!fail.status.success());
}

#[tokio::test]
#[ignore = "requires network access to crates.io and docs.rs"]
async fn live_docs_rs_get_item_serde_deserialize() {
    let cache_dir = TempDir::new().unwrap();
    let server = McpServer::new(
        DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        DocsRsClient::new().unwrap(),
    );

    let md = server
        .lookup_item(GetItemParams {
            crate_name: "serde".to_owned(),
            version: None,
            path: "serde::de::Deserialize".to_owned(),
            include: None,
            source: None,
            member: None,
        })
        .await
        .unwrap();

    assert!(md.contains("# serde::de::Deserialize"));
    assert!(md.contains("pub trait Deserialize"));
    assert!(md.contains("fn deserialize"));

    // Pre-2025-05-23 release should return a clear DocsRsUnavailable error.
    let err = server
        .lookup_item(GetItemParams {
            crate_name: "serde".to_owned(),
            version: Some("1.0.200".to_owned()),
            path: "serde::de::Deserialize".to_owned(),
            include: Some(vec![IncludeSection::Signature]),
            source: None,
            member: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ToolError::Source(SourceError::DocsRsUnavailable {
            crate_name: _,
            version: _,
        })
    ));
}
