//! End-to-end stdio MCP server and CLI `call` tests against offline fixtures,
//! plus `#[ignore]` live docs.rs checks.

mod common;

use common::fixtures::{get_item_params, seed_semver};
use common::stdio::{read_json_line, send_json};
use rust_docs_mcp::cache::{DEFAULT_LRU_CAPACITY, DocsCache};
use rust_docs_mcp::docs_rs::{DocsRsClient, SourceError};
use rust_docs_mcp::mcp::{McpServer, ToolError};
use rust_docs_mcp::query::IncludeSection;
use rust_docs_mcp::surface::TOOL_SPECS;
use serde_json::json;
use std::io::BufReader;
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn mcp_stdio_get_item_and_errors_against_fixture() {
    let cache_dir = TempDir::new().unwrap();
    seed_semver(cache_dir.path(), "1.0.28");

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

    // 2. Verify tools/list metadata, titles, annotations, and outputSchema against TOOL_SPECS.
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    );
    let list_resp = read_json_line(&mut stdout);
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), TOOL_SPECS.len());
    for spec in TOOL_SPECS {
        let tool = tools
            .iter()
            .find(|t| t["name"] == spec.name)
            .unwrap_or_else(|| panic!("missing tool `{}` in tools/list", spec.name));
        let [ro, d, id, ow] = spec.hints;
        assert_eq!(tool["title"], spec.title, "{} title", spec.name);
        assert_eq!(
            tool["annotations"]["readOnlyHint"], ro,
            "{} readOnly",
            spec.name
        );
        assert_eq!(
            tool["annotations"]["destructiveHint"], d,
            "{} destructive",
            spec.name
        );
        assert_eq!(
            tool["annotations"]["idempotentHint"], id,
            "{} idempotent",
            spec.name
        );
        assert_eq!(
            tool["annotations"]["openWorldHint"], ow,
            "{} openWorld",
            spec.name
        );
        assert_eq!(
            tool.get("outputSchema").is_some(),
            spec.structured_output,
            "{} outputSchema presence",
            spec.name
        );
    }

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

    // 7. Call search_items (fuzzy typo, browse with kind filter, and invalid kind error).
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "search_items",
                "arguments": {
                    "crate": "semver",
                    "version": "1.0.28",
                    "query": "Verson",
                    "limit": 5
                }
            }
        }),
    );
    let search_resp = read_json_line(&mut stdout);
    assert_ne!(search_resp["result"]["isError"], true);
    let search_text = search_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        search_text.contains("`semver::Version` (struct, #75)"),
        "got:\n{search_text}"
    );
    assert_eq!(
        search_resp["result"]["structuredContent"]["crate"],
        "semver"
    );
    assert_eq!(
        search_resp["result"]["structuredContent"]["hits"][0]["path"],
        "semver::Version"
    );

    // 8. Batch get_item mixing Rust path, numeric item ID, and a missing item.
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "get_item",
                "arguments": {
                    "crate": "semver",
                    "version": "1.0.28",
                    "items": ["semver::Op", "75", "semver::Nope"],
                    "include": ["signature"]
                }
            }
        }),
    );
    let batch_resp = read_json_line(&mut stdout);
    assert_ne!(batch_resp["result"]["isError"], true);
    let batch_text = batch_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(batch_text.contains("pub enum Op"), "got:\n{batch_text}");
    assert!(
        batch_text.contains("pub struct Version"),
        "got:\n{batch_text}"
    );
    assert!(batch_text.contains("not found"), "got:\n{batch_text}");

    // 9. Invalid search kind produces MCP tool error (`isError: true`).
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "search_items",
                "arguments": {
                    "crate": "semver",
                    "version": "1.0.28",
                    "kind": "not_a_kind"
                }
            }
        }),
    );
    let bad_kind = read_json_line(&mut stdout);
    assert_eq!(bad_kind["result"]["isError"], true);

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "server exited with {status}");
}

#[test]
fn cli_call_get_item_works_offline_on_fixture() {
    let cache_dir = TempDir::new().unwrap();
    seed_semver(cache_dir.path(), "1.0.28");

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

    let search = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .arg("call")
        .arg("search_items")
        .arg("--params")
        .arg(r#"{"crate":"semver","version":"1.0.28","kind":"enum"}"#)
        .output()
        .unwrap();
    assert!(
        search.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&search.stderr)
    );
    let search_out = String::from_utf8(search.stdout).unwrap();
    assert!(
        search_out.contains("`semver::Op` (enum,"),
        "got:\n{search_out}"
    );
}

#[tokio::test]
async fn get_item_suggests_at_most_three_near_names_from_same_module() {
    use rust_docs_mcp::cache::write_atomic;

    let cache_dir = TempDir::new().unwrap();
    let json = br#"{
      "root": 0,
      "format_version": 61,
      "index": {
        "0": {"id": 0, "name": "demo", "inner": {"module": {"items": [1, 2, 3, 4, 5, 6, 7]}}},
        "1": {"id": 1, "name": null, "inner": {"use": {"source": "crate::de::from_str", "name": "from_str", "id": 10, "is_glob": false}}},
        "2": {"id": 2, "name": "item_a", "inner": {"function": {}}},
        "3": {"id": 3, "name": "item_b", "inner": {"function": {}}},
        "4": {"id": 4, "name": "item_c", "inner": {"function": {}}},
        "5": {"id": 5, "name": "item_d", "inner": {"function": {}}},
        "6": {"id": 6, "name": "item_e", "inner": {"function": {}}},
        "7": {"id": 7, "name": "sub", "inner": {"module": {"items": [8]}}},
        "8": {"id": 8, "name": "from_string", "inner": {"function": {}}},
        "10": {"id": 10, "name": "from_str", "inner": {"function": {}}}
      },
      "paths": {}
    }"#;
    write_atomic(&cache_dir.path().join("crates/demo/1.0.0/docs.json"), json).unwrap();
    let server = McpServer::new(
        DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        DocsRsClient::new().unwrap(),
    );

    // Near typo suggests same-module re-export `demo::from_str`, not `demo::sub::from_string`.
    let mut typo = get_item_params("demo", "demo::from_string");
    typo.version = Some("1.0.0".to_owned());
    let err = server.lookup_item(typo).await.unwrap_err().to_string();
    assert!(
        err.contains(". Did you mean `demo::from_str`? Use `search_items` to find its path"),
        "expected same-module suggestion with clean punctuation, got: {err}"
    );
    assert!(!err.contains("?;"), "got: {err}");
    assert!(!err.contains("demo::sub::from_string"), "got: {err}");

    // At most 3 suggestions when more than 3 near names exist in the same module.
    let mut many = get_item_params("demo", "demo::item_z");
    many.version = Some("1.0.0".to_owned());
    let many_err = server.lookup_item(many).await.unwrap_err().to_string();
    assert!(
        many_err.contains(". Did you mean `demo::item_a`, `demo::item_b`, `demo::item_c`? Use "),
        "expected capped top-3 suggestions, got: {many_err}"
    );
    assert!(!many_err.contains("demo::item_d"), "got: {many_err}");

    // Unrelated missing name gets no "did you mean" clause.
    let mut far = get_item_params("demo", "demo::completely_unrelated");
    far.version = Some("1.0.0".to_owned());
    let far_err = server.lookup_item(far).await.unwrap_err().to_string();
    assert!(!far_err.contains("did you mean"), "got: {far_err}");

    // Exact hit stays clean with no suggestion text.
    let mut exact = get_item_params("demo", "demo::from_str");
    exact.version = Some("1.0.0".to_owned());
    let ok = server.lookup_item(exact).await.unwrap();
    assert!(ok.contains("# demo::from_str"), "got: {ok}");
    assert!(!ok.contains("did you mean"), "got: {ok}");
}

#[tokio::test]
async fn get_item_suggests_middle_segment_and_associated_item_typos() {
    use rust_docs_mcp::cache::write_atomic;

    let cache_dir = TempDir::new().unwrap();
    let json = br#"{
      "root": 0,
      "format_version": 61,
      "index": {
        "0": {"id": 0, "name": "demo", "inner": {"module": {"items": [1]}}},
        "1": {"id": 1, "name": "sync", "inner": {"module": {"items": [2, 6, 9]}}},
        "2": {"id": 2, "name": "Mutex", "inner": {"struct": {"kind": {"plain": {"fields": [11]}}, "impls": [3, 4]}}},
        "3": {"id": 3, "name": null, "inner": {"impl": {"items": [5]}}},
        "4": {"id": 4, "name": null, "inner": {"impl": {"trait": {"path": "Debug"}, "items": [12]}}},
        "5": {"id": 5, "name": "lock", "inner": {"function": {}}},
        "6": {"id": 6, "name": "Mode", "inner": {"enum": {"variants": [7], "impls": []}}},
        "7": {"id": 7, "name": "Variant", "inner": {"variant": {"kind": "plain"}}},
        "9": {"id": 9, "name": "Lockable", "inner": {"trait": {"items": [10]}}},
        "10": {"id": 10, "name": "acquire", "inner": {"function": {}}},
        "11": {"id": 11, "name": "inner", "inner": {"struct_field": {"primitive": "u32"}}},
        "12": {"id": 12, "name": "fmt", "inner": {"function": {}}}
      },
      "paths": {}
    }"#;
    write_atomic(&cache_dir.path().join("crates/demo/1.0.0/docs.json"), json).unwrap();
    let server = McpServer::new(
        DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        DocsRsClient::new().unwrap(),
    );
    let lookup_err = |path: &str| {
        let mut p = get_item_params("demo", path);
        p.version = Some("1.0.0".to_owned());
        let srv = &server;
        async move { srv.lookup_item(p).await.unwrap_err().to_string() }
    };

    // Middle-segment typo recovers full resolving path.
    let mid = lookup_err("demo::snyc::Mutex").await;
    assert!(
        mid.contains(". Did you mean `demo::sync::Mutex`? Use `search_items`"),
        "got: {mid}"
    );
    // Middle-segment typo does not suggest a non-existent tail.
    let bad_tail = lookup_err("demo::snyc::NoSuchType").await;
    assert!(!bad_tail.contains("Did you mean"), "got: {bad_tail}");

    // Type-name typo before a valid associated item recovers full path.
    let mid_type = lookup_err("demo::sync::Mutx::lock").await;
    assert!(
        mid_type.contains(". Did you mean `demo::sync::Mutex::lock`?"),
        "got: {mid_type}"
    );

    // Associated-item typos: inherent method, struct field, enum variant, trait item.
    for (query, expected) in [
        ("demo::sync::Mutex::lok", "`demo::sync::Mutex::lock`"),
        ("demo::sync::Mutex::iner", "`demo::sync::Mutex::inner`"),
        ("demo::sync::Mode::Varian", "`demo::sync::Mode::Variant`"),
        (
            "demo::sync::Lockable::acquir",
            "`demo::sync::Lockable::acquire`",
        ),
    ] {
        let err = lookup_err(query).await;
        assert!(
            err.contains(&format!(". Did you mean {expected}?")),
            "for {query} expected {expected}, got: {err}"
        );
    }

    // Distant associated-item miss stays suggestion-free.
    let far = lookup_err("demo::sync::Mutex::completely_unrelated").await;
    assert!(!far.contains("Did you mean"), "got: {far}");
}

#[tokio::test]
async fn get_item_suggests_near_names_past_512_items_in_large_modules() {
    use rust_docs_mcp::cache::write_atomic;
    use std::fmt::Write as _;

    // Place `alpha_early` first and `omega_late` past the 512th item; both must be suggested.
    let mut ids = Vec::with_capacity(600);
    let mut entries = String::new();
    ids.push(1usize);
    let _ = write!(
        entries,
        r#""1": {{"id": 1, "name": "alpha_early", "inner": {{"function": {{}}}}}}"#
    );
    for id in 2..=560usize {
        ids.push(id);
        let _ = write!(
            entries,
            r#", "{id}": {{"id": {id}, "name": "pad_{id:04}", "inner": {{"function": {{}}}}}}"#
        );
    }
    ids.push(561);
    let _ = write!(
        entries,
        r#", "561": {{"id": 561, "name": "omega_late", "inner": {{"function": {{}}}}}}"#
    );
    let id_list = ids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let json = format!(
        r#"{{"root": 0, "format_version": 61, "index": {{"0": {{"id": 0, "name": "big", "inner": {{"module": {{"items": [{id_list}]}}}}}}, {entries}}}, "paths": {{}}}}"#
    );

    let cache_dir = TempDir::new().unwrap();
    write_atomic(
        &cache_dir.path().join("crates/big/1.0.0/docs.json"),
        json.as_bytes(),
    )
    .unwrap();
    let server = McpServer::new(
        DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        DocsRsClient::new().unwrap(),
    );

    let mut early = get_item_params("big", "big::alpha_earl");
    early.version = Some("1.0.0".to_owned());
    let early_err = server.lookup_item(early).await.unwrap_err().to_string();
    assert!(
        early_err.contains(". Did you mean `big::alpha_early`?"),
        "got: {early_err}"
    );

    let mut late = get_item_params("big", "big::omega_lat");
    late.version = Some("1.0.0".to_owned());
    let late_err = server.lookup_item(late).await.unwrap_err().to_string();
    assert!(
        late_err.contains(". Did you mean `big::omega_late`?"),
        "near candidate past 512th item must be suggested, got: {late_err}"
    );
}

#[tokio::test]
async fn get_item_distinguishes_yanked_version_from_missing_version() {
    use common::mock_http::{MockHttp, response};
    use rust_docs_mcp::docs_rs::Endpoints;

    let http = MockHttp::start(|path| match path {
        "/de/mo/demo" => response(
            "200 OK",
            b"{\"vers\":\"1.0.0\",\"yanked\":false}\n{\"vers\":\"1.0.1\",\"yanked\":true}\n",
        ),
        _ => response("404 Not Found", b""),
    });
    let cache_dir = TempDir::new().unwrap();
    let client = DocsRsClient::with_endpoints(Endpoints {
        index: http.url(),
        docs: http.url(),
        archive: http.url(),
    })
    .unwrap();
    let server = McpServer::new(
        DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        client,
    );

    let mut yanked = get_item_params("demo", "demo::Thing");
    yanked.version = Some("1.0.1".to_owned());
    let yank_err = server.lookup_item(yanked).await.unwrap_err().to_string();
    assert!(
        yank_err.contains("1.0.1") && yank_err.contains("is yanked"),
        "expected yanked version message, got: {yank_err}"
    );
    assert!(
        !yank_err.contains("non-yanked"),
        "old 1.1.0 wording must be absent, got: {yank_err}"
    );

    let mut missing = get_item_params("demo", "demo::Thing");
    missing.version = Some("9.9.9".to_owned());
    let miss_err = server.lookup_item(missing).await.unwrap_err().to_string();
    assert!(
        miss_err.contains("9.9.9") && miss_err.contains("was not found"),
        "expected missing version message, got: {miss_err}"
    );
    assert!(!miss_err.contains("yanked"), "got: {miss_err}");
}

#[tokio::test]
async fn docs_rs_unavailable_error_shows_valid_nested_cache_crate_source_hint() {
    use common::mock_http::{MockHttp, response};
    use rust_docs_mcp::cache_tools::CacheCrateParams;
    use rust_docs_mcp::docs_rs::Endpoints;

    let http = MockHttp::start(|path| match path {
        "/de/mo/demo" => response("200 OK", b"{\"vers\":\"1.0.0\",\"yanked\":false}\n"),
        _ => response("404 Not Found", b""),
    });
    let cache_dir = TempDir::new().unwrap();
    let client = DocsRsClient::with_endpoints(Endpoints {
        index: http.url(),
        docs: http.url(),
        archive: http.url(),
    })
    .unwrap();
    let server = McpServer::new(
        DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        client,
    );

    let mut params = get_item_params("demo", "demo::Thing");
    params.version = Some("1.0.0".to_owned());
    let err = server.lookup_item(params).await.unwrap_err().to_string();
    let expected_json = r#"{"source": {"type": "registry", "crate": "demo", "version": "1.0.0"}}"#;
    assert!(
        err.contains(expected_json),
        "expected nested source hint `{expected_json}`, got: {err}"
    );
    serde_json::from_str::<CacheCrateParams>(expected_json)
        .expect("hint JSON must deserialize into CacheCrateParams");
}

#[tokio::test]
async fn cache_status_labels_read_tool_and_legacy_registry_entries_as_docs_rs() {
    use common::mock_http::{MockHttp, response};
    use rust_docs_mcp::cache_tools::{CacheStatusParams, cache_status};
    use rust_docs_mcp::docs_rs::Endpoints;

    const ITOA_V61: &[u8] = include_bytes!("fixtures/itoa-1.0.19-v61.json.zst");

    let http = MockHttp::start(|path| match path {
        "/it/oa/itoa" => response("200 OK", b"{\"vers\":\"1.0.19\",\"yanked\":false}\n"),
        "/crate/itoa/1.0.19/json" => response("200 OK", ITOA_V61),
        _ => response("404 Not Found", b""),
    });
    let cache_dir = TempDir::new().unwrap();
    // Seed a legacy registry entry without `source.json`.
    seed_semver(cache_dir.path(), "1.0.28");

    let client = DocsRsClient::with_endpoints(Endpoints {
        index: http.url(),
        docs: http.url(),
        archive: http.url(),
    })
    .unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let server = McpServer::new(cache, client);

    // Populate `itoa` via a read tool (`get_item`).
    let md = server
        .lookup_item(get_item_params("itoa", "itoa::Buffer"))
        .await
        .unwrap();
    assert!(md.contains("# itoa::Buffer"), "got: {md}");

    let status_cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let status = cache_status(&status_cache, CacheStatusParams { crates: None })
        .await
        .unwrap();
    let text = status.to_compact_text();
    assert!(
        text.contains("## itoa 1.0.19 [docs.rs]"),
        "expected [docs.rs] for read-tool entry, got:\n{text}"
    );
    assert!(
        text.contains("## semver 1.0.28 [docs.rs]"),
        "expected [docs.rs] for legacy registry entry, got:\n{text}"
    );
    assert!(!text.contains("[cached]"), "got:\n{text}");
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
        .lookup_item(get_item_params("serde", "serde::de::Deserialize"))
        .await
        .unwrap();

    assert!(md.contains("# serde::de::Deserialize"));
    assert!(md.contains("pub trait Deserialize"));
    assert!(md.contains("fn deserialize"));

    // Pre-2025-05-23 release should return a clear DocsRsUnavailable error.
    let mut old_params = get_item_params("serde", "serde::de::Deserialize");
    old_params.version = Some("1.0.200".to_owned());
    old_params.include = Some(vec![IncludeSection::Signature]);
    let err = server.lookup_item(old_params).await.unwrap_err();
    assert!(matches!(
        err,
        ToolError::Source(SourceError::DocsRsUnavailable {
            crate_name: _,
            version: _,
        })
    ));
}
