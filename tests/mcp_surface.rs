//! Integration tests for the MCP surface: protocol negotiation (2024-11-05 and
//! 2026-07-28), annotations, structured output, resources, cache hints,
//! resource links, and completions.

mod common;

use common::fixtures::seed_semver;
use common::stdio::StdioClient;
use rmcp::handler::server::router::tool::{ToolRoute, ToolRouter};
use rmcp::handler::server::tool::IntoCallToolResult as _;
use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock, ProtocolVersion, Tool};
use rust_docs_mcp::cache::write_atomic;
use rust_docs_mcp::rustdoc;
use rust_docs_mcp::surface::{
    self, CACHE_RESOURCE_URI, CacheStatus, CachedCrate, IMMUTABLE_TTL_MS, ITEM_RESOURCE_TEMPLATE,
    MUTABLE_VERSION_TTL_MS, SERVER_INSTRUCTIONS, SOURCE_RESOURCE_TEMPLATE, StructuredResult,
    TOOL_SPECS,
};
use serde_json::{Value, json};
use std::fs;
use tempfile::TempDir;

const ITOA_V61: &[u8] = include_bytes!("fixtures/itoa-1.0.19-v61.json.zst");

fn meta_2026() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

#[test]
fn protocol_negotiation_legacy_2024_11_05_client() {
    let dir = TempDir::new().unwrap();
    seed_semver(dir.path(), "1.0.28");
    let mut client = StdioClient::spawn(dir.path());

    let init = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "legacy-client", "version": "1.0.0" }
        }
    }));
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["title"], "Rust Docs MCP");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert!(init["result"]["capabilities"]["resources"].is_object());
    assert!(init["result"]["capabilities"]["completions"].is_object());
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert_eq!(instructions, SERVER_INSTRUCTIONS);
    assert!(instructions.lines().count() <= 3);

    client.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    // tools/list: annotations present, no outputSchema on get_item, no 2026-07-28 fields.
    let list = client.request(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}
    }));
    assert!(list["result"].get("resultType").is_none());
    assert!(list["result"].get("ttlMs").is_none());
    let tool = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "get_item")
        .expect("get_item is listed");
    assert_eq!(tool["title"], "Get Rust Item Documentation");
    assert!(tool.get("outputSchema").is_none());
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    assert_eq!(tool["annotations"]["destructiveHint"], false);
    assert_eq!(tool["annotations"]["idempotentHint"], true);
    assert_eq!(tool["annotations"]["openWorldHint"], true);

    // tools/call on 2024-11-05 must NOT emit resource_link blocks or structuredContent.
    let call = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "get_item",
            "arguments": { "crate": "semver", "version": "1.0.28", "path": "semver::Version" }
        }
    }));
    let content = call["result"]["content"].as_array().unwrap();
    assert_eq!(
        content.len(),
        1,
        "legacy client must not receive resource_link: {content:?}"
    );
    assert_eq!(content[0]["type"], "text");
    assert!(call["result"].get("structuredContent").is_none());
    assert!(call["result"].get("resultType").is_none());

    // resources/read on 2024-11-05 strips cache hints and keeps -32002 for missing items.
    let read_ok = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "resources/read",
        "params": { "uri": "rustdoc://semver/1.0.28/item/semver::Version" }
    }));
    assert!(read_ok["result"].get("ttlMs").is_none());
    assert!(read_ok["result"].get("cacheScope").is_none());
    assert!(read_ok["result"].get("resultType").is_none());
    assert_eq!(
        read_ok["result"]["contents"][0]["text"], content[0]["text"],
        "item resource must reuse get_item rendering"
    );

    let read_miss = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "resources/read",
        "params": { "uri": "rustdoc://semver/1.0.28/item/semver::Missing" }
    }));
    assert_eq!(read_miss["error"]["code"], -32002);

    client.shutdown();
}

#[test]
fn protocol_negotiation_current_2026_07_28_client() {
    let dir = TempDir::new().unwrap();
    seed_semver(dir.path(), "1.0.28");
    let mut client = StdioClient::spawn(dir.path());

    // 2026-07-28 uses server/discover + per-request _meta without initialize.
    let discover = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "server/discover",
        "params": { "_meta": meta_2026() }
    }));
    let versions: Vec<&str> = discover["result"]["supportedVersions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(versions.contains(&"2024-11-05"), "got {versions:?}");
    assert!(versions.contains(&"2026-07-28"), "got {versions:?}");
    assert_eq!(discover["result"]["instructions"], SERVER_INSTRUCTIONS);
    assert!(discover["result"]["capabilities"]["resources"].is_object());
    assert!(discover["result"]["capabilities"]["completions"].is_object());

    // tools/call on 2026-07-28 emits Markdown text + resource_link + resultType.
    let call = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "_meta": meta_2026(),
            "name": "get_item",
            "arguments": { "crate": "semver", "version": "1.0.28", "path": "Version" }
        }
    }));
    assert_eq!(call["result"]["resultType"], "complete");
    assert!(call["result"].get("structuredContent").is_none());
    let content = call["result"]["content"].as_array().unwrap();
    assert_eq!(
        content.len(),
        2,
        "2026-07-28 client must receive resource_link: {content:?}"
    );
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "resource_link");
    assert_eq!(
        content[1]["uri"],
        "rustdoc://semver/1.0.28/item/semver::Version"
    );
    assert_eq!(content[1]["mimeType"], "text/markdown");

    // Exact crates.io version resource gets long-lived public cache hints.
    let exact = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "resources/read",
        "params": {
            "_meta": meta_2026(),
            "uri": "rustdoc://semver/1.0.28/item/semver::Version"
        }
    }));
    assert_eq!(exact["result"]["resultType"], "complete");
    assert_eq!(exact["result"]["ttlMs"], IMMUTABLE_TTL_MS);
    assert_eq!(exact["result"]["cacheScope"], "public");

    // Mutable selector ("latest") gets short TTL cache hints.
    let latest = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "resources/read",
        "params": {
            "_meta": meta_2026(),
            "uri": "rustdoc://semver/latest/item/semver::Version"
        }
    }));
    assert_eq!(latest["result"]["ttlMs"], MUTABLE_VERSION_TTL_MS);
    assert_eq!(latest["result"]["cacheScope"], "public");

    // Cache inventory resource is volatile and private.
    let cache = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "resources/read",
        "params": { "_meta": meta_2026(), "uri": CACHE_RESOURCE_URI }
    }));
    assert_eq!(cache["result"]["ttlMs"], 0);
    assert_eq!(cache["result"]["cacheScope"], "private");

    // Missing resource maps to -32602 on 2026-07-28.
    let miss = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "resources/read",
        "params": {
            "_meta": meta_2026(),
            "uri": "rustdoc://semver/1.0.28/item/semver::Missing"
        }
    }));
    assert_eq!(miss["error"]["code"], -32602);

    client.shutdown();
}

#[test]
fn resources_list_templates_and_source_reads_with_security_checks() {
    let dir = TempDir::new().unwrap();
    seed_semver(dir.path(), "1.0.28");

    let source_dir = dir.path().join("crates/semver/1.0.28/source/src");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("lib.rs"), "pub struct Version;\n").unwrap();

    let outside_secret = dir.path().join("secret.txt");
    fs::write(&outside_secret, "TOP_SECRET").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        &outside_secret,
        dir.path().join("crates/semver/1.0.28/source/escape.rs"),
    )
    .unwrap();

    let mut client = StdioClient::spawn(dir.path());

    // resources/list
    let res_list = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "resources/list",
        "params": { "_meta": meta_2026() }
    }));
    let resources = res_list["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0]["uri"], CACHE_RESOURCE_URI);

    // Unexpected cursor is rejected with -32602.
    let bad_cursor = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "resources/list",
        "params": { "_meta": meta_2026(), "cursor": "bogus" }
    }));
    assert_eq!(bad_cursor["error"]["code"], -32602);

    // resources/templates/list
    let tmpl_list = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "resources/templates/list",
        "params": { "_meta": meta_2026() }
    }));
    let templates: Vec<&str> = tmpl_list["result"]["resourceTemplates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["uriTemplate"].as_str())
        .collect();
    assert_eq!(
        templates,
        vec![ITEM_RESOURCE_TEMPLATE, SOURCE_RESOURCE_TEMPLATE]
    );
    assert_eq!(tmpl_list["result"]["ttlMs"], IMMUTABLE_TTL_MS);
    assert_eq!(tmpl_list["result"]["cacheScope"], "public");

    // Read rustdoc://cache JSON.
    let cache_res = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "resources/read",
        "params": { "_meta": meta_2026(), "uri": CACHE_RESOURCE_URI }
    }));
    let cache_text = cache_res["result"]["contents"][0]["text"].as_str().unwrap();
    let parsed: CacheStatus = serde_json::from_str(cache_text).unwrap();
    assert_eq!(
        parsed.crates,
        vec![CachedCrate {
            name: "semver".to_owned(),
            versions: vec!["1.0.28".to_owned()],
        }]
    );
    assert_eq!(parsed.entries.len(), 1);
    assert!(parsed.total_bytes > 0);

    // Read percent-encoded item URI.
    let item_res = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "resources/read",
        "params": {
            "_meta": meta_2026(),
            "uri": "rustdoc://semver/1.0.28/item/semver%3A%3AVersion"
        }
    }));
    let item_text = item_res["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(item_text.contains("# semver::Version"));
    assert_eq!(
        item_res["result"]["contents"][0]["mimeType"],
        "text/markdown"
    );

    // Read cached source file with immutable public hints.
    let src_res = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "resources/read",
        "params": {
            "_meta": meta_2026(),
            "uri": "rustdoc://semver/1.0.28/source/src/lib.rs"
        }
    }));
    assert_eq!(
        src_res["result"]["contents"][0]["text"],
        "pub struct Version;\n"
    );
    assert_eq!(src_res["result"]["contents"][0]["mimeType"], "text/x-rust");
    assert_eq!(src_res["result"]["ttlMs"], IMMUTABLE_TTL_MS);
    assert_eq!(src_res["result"]["cacheScope"], "public");

    // Path traversal is rejected.
    let traversal = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "resources/read",
        "params": {
            "_meta": meta_2026(),
            "uri": "rustdoc://semver/1.0.28/source/../docs.json"
        }
    }));
    assert_eq!(traversal["error"]["code"], -32602);

    // Symlink escape outside crate source root is rejected.
    #[cfg(unix)]
    {
        let escape = client.request(&json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "resources/read",
            "params": {
                "_meta": meta_2026(),
                "uri": "rustdoc://semver/1.0.28/source/escape.rs"
            }
        }));
        assert_eq!(escape["error"]["code"], -32602);
    }

    client.shutdown();
}

#[test]
fn completions_for_crate_version_and_item_path_work_offline() {
    let dir = TempDir::new().unwrap();
    seed_semver(dir.path(), "1.0.27");
    seed_semver(dir.path(), "1.0.28");
    let serde_path = dir.path().join("crates/serde/1.0.219/docs.json");
    write_atomic(
        &serde_path,
        br#"{"root":0,"format_version":61,"index":{"0":{"id":0,"name":"serde","inner":{"module":{"items":[]}}}},"paths":{}}"#,
    )
    .unwrap();

    let mut client = StdioClient::spawn(dir.path());
    let _init = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "comp-client", "version": "1.0.0" }
        }
    }));
    client.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    // Crate completion.
    let crates = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/resource", "uri": ITEM_RESOURCE_TEMPLATE },
            "argument": { "name": "crate", "value": "sem" }
        }
    }));
    assert_eq!(crates["result"]["completion"]["values"], json!(["semver"]));
    assert_eq!(crates["result"]["completion"]["total"], 1);
    assert_eq!(crates["result"]["completion"]["hasMore"], false);

    // Version completion sorted newest first.
    let versions = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/resource", "uri": ITEM_RESOURCE_TEMPLATE },
            "argument": { "name": "version", "value": "1.0" },
            "context": { "arguments": { "crate": "semver" } }
        }
    }));
    assert_eq!(
        versions["result"]["completion"]["values"],
        json!(["1.0.28", "1.0.27"])
    );

    // Item path completion (full prefix and root-stripped prefix).
    let full_paths = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/resource", "uri": ITEM_RESOURCE_TEMPLATE },
            "argument": { "name": "path", "value": "semver::Ver" },
            "context": { "arguments": { "crate": "semver", "version": "1.0.28" } }
        }
    }));
    let vals: Vec<&str> = full_paths["result"]["completion"]["values"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(vals.contains(&"semver::Version"), "got {vals:?}");
    assert!(vals.contains(&"semver::VersionReq"), "got {vals:?}");

    let short_paths = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/resource", "uri": ITEM_RESOURCE_TEMPLATE },
            "argument": { "name": "path", "value": "Ver" },
            "context": { "arguments": { "crate": "semver", "version": "1.0.28" } }
        }
    }));
    assert_eq!(
        short_paths["result"]["completion"]["values"],
        full_paths["result"]["completion"]["values"]
    );

    // Uncached crate returns empty completion without network.
    let uncached = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/resource", "uri": ITEM_RESOURCE_TEMPLATE },
            "argument": { "name": "path", "value": "" },
            "context": { "arguments": { "crate": "not-cached-crate", "version": "1.0.0" } }
        }
    }));
    assert_eq!(uncached["result"]["completion"]["values"], json!([]));

    // Unsupported completion reference returns -32602.
    let bad_ref = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/prompt", "name": "removed" },
            "argument": { "name": "crate", "value": "" }
        }
    }));
    assert_eq!(bad_ref["error"]["code"], -32602);

    client.shutdown();
}

#[test]
fn completion_offers_what_reads_load_including_variant_only_versions() {
    let dir = TempDir::new().unwrap();
    seed_semver(dir.path(), "1.0.27");
    let source_only = dir.path().join("crates/semver/1.0.28/source/src/lib.rs");
    write_atomic(&source_only, b"pub struct Version;\n").unwrap();
    // `itoa` is cached only as one feature variant, which an item read with omitted
    // feature options loads.
    let itoa_variant = dir
        .path()
        .join("crates/itoa/1.0.19/variants/feature-only/docs.json");
    write_atomic(&itoa_variant, &rustdoc::decode_bytes(ITOA_V61).unwrap()).unwrap();

    let mut client = StdioClient::spawn(dir.path());
    let _init = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "comp-client", "version": "1.0.0" }
        }
    }));
    client.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let resp = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/resource", "uri": ITEM_RESOURCE_TEMPLATE },
            "argument": { "name": "path", "value": "Ver" },
            "context": { "arguments": { "crate": "semver", "version": "latest" } }
        }
    }));
    let vals: Vec<&str> = resp["result"]["completion"]["values"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        vals.contains(&"semver::Version"),
        "expected item completions from 1.0.27 with docs.json, got {vals:?}"
    );

    let resp = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/resource", "uri": ITEM_RESOURCE_TEMPLATE },
            "argument": { "name": "path", "value": "Buf" },
            "context": { "arguments": { "crate": "itoa", "version": "latest" } }
        }
    }));
    assert_eq!(
        resp["result"]["completion"]["values"],
        json!(["itoa::Buffer"]),
        "got: {resp}"
    );

    // Crate and version completion list the variant-only version too.
    for (id, argument, value, expected) in [
        (4, "crate", "ito", json!(["itoa"])),
        (5, "version", "1.", json!(["1.0.19"])),
    ] {
        let resp = client.request(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "completion/complete",
            "params": {
                "ref": { "type": "ref/resource", "uri": ITEM_RESOURCE_TEMPLATE },
                "argument": { "name": argument, "value": value },
                "context": { "arguments": { "crate": "itoa" } }
            }
        }));
        assert_eq!(
            resp["result"]["completion"]["values"], expected,
            "got: {resp}"
        );
    }
    client.shutdown();
}

#[test]
fn annotations_and_structured_output_registry_covers_all_six_tools() {
    let mut router: ToolRouter<()> = ToolRouter::new();
    let empty_schema = rmcp::handler::server::common::schema_for_empty_input();
    for spec in TOOL_SPECS {
        let mut tool = Tool::new(spec.name, "desc", empty_schema.clone());
        // Deliberately attach an output schema to both cache_status and get_item to prove
        // apply_tool_metadata preserves it for structured tools and strips it from get_item.
        if spec.name == "cache_status" || spec.name == "get_item" {
            tool = tool.with_raw_output_schema(surface::output_schema::<CacheStatus>());
        }
        router.add_route(ToolRoute::new_dyn(tool, |_| {
            Box::pin(async { Ok(CallToolResult::success(vec![ContentBlock::text("ok")]).into()) })
        }));
    }

    surface::apply_tool_metadata(&mut router);

    let expected = [
        ("cache_crate", false, false, true, true),
        ("remove_crate", false, true, true, false),
        ("cache_status", true, false, true, false),
        ("crate_overview", true, false, true, true),
        ("search_items", true, false, true, true),
        ("get_item", true, false, true, true),
    ];
    for (name, ro, d, id, ow) in expected {
        let tool = router.get(name).expect("tool registered");
        assert!(tool.title.as_deref().is_some_and(|t| !t.is_empty()));
        let ann = tool.annotations.as_ref().expect("annotations applied");
        assert_eq!(ann.read_only_hint, Some(ro), "{name} readOnlyHint");
        assert_eq!(ann.destructive_hint, Some(d), "{name} destructiveHint");
        assert_eq!(ann.idempotent_hint, Some(id), "{name} idempotentHint");
        assert_eq!(ann.open_world_hint, Some(ow), "{name} openWorldHint");
        if name == "cache_status" {
            assert!(tool.output_schema.is_some());
        } else if name == "get_item" {
            assert!(tool.output_schema.is_none(), "get_item must stay Markdown");
        }
    }

    let status = CacheStatus {
        crates: vec![CachedCrate {
            name: "semver".to_owned(),
            versions: vec!["1.0.28".to_owned()],
        }],
        entries: Vec::new(),
        total_bytes: 0,
    };
    let resp = StructuredResult {
        text: status.to_compact_text(),
        data: status.clone(),
        links: Vec::new(),
    }
    .into_call_tool_result()
    .unwrap();
    let CallToolResponse::Complete(res) =
        surface::adapt_call_tool_response(resp, Some(&ProtocolVersion::V_2025_06_18))
    else {
        panic!("expected complete result");
    };
    let text = res.content[0].as_text().unwrap().text.as_str();
    assert!(
        !text.starts_with('{'),
        "text content should be compact prose, not JSON"
    );
    assert!(text.contains("semver: 1.0.28"));
    assert_eq!(
        res.structured_content,
        Some(serde_json::to_value(status).unwrap())
    );
}

#[test]
fn unknown_tool_parameters_are_rejected_with_valid_field_names() {
    let dir = TempDir::new().unwrap();
    seed_semver(dir.path(), "1.0.28");
    let mut client = StdioClient::spawn(dir.path());

    let list = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": { "_meta": meta_2026() }
    }));
    for tool in list["result"]["tools"].as_array().unwrap() {
        assert_eq!(
            tool["inputSchema"]["additionalProperties"],
            json!(false),
            "tool {} inputSchema must forbid unknown properties: {tool}",
            tool["name"]
        );
    }

    let cases = [
        (
            "get_item",
            json!({ "crate": "semver", "version": "1.0.28", "path": "semver::Version", "inclde": ["signature"] }),
            "inclde",
            "include",
        ),
        (
            "search_items",
            json!({ "crate": "semver", "limt": 5 }),
            "limt",
            "limit",
        ),
        (
            "crate_overview",
            json!({ "crate": "semver", "section": ["deps"] }),
            "section",
            "sections",
        ),
        (
            "cache_crate",
            json!({ "source": { "type": "registry", "crate": "semver", "versoin": "1.0.28" } }),
            "source.versoin",
            "version",
        ),
        (
            "get_item",
            json!({ "crate": "semver", "path": "semver::Version", "source": { "type": "registry", "crate": "semver", "versoin": "1.0.28" } }),
            "source.versoin",
            "version",
        ),
        (
            "cache_status",
            json!({ "crate": "semver" }),
            "crate",
            "crates",
        ),
        (
            "remove_crate",
            json!({ "crate": "semver", "ver": "1.0.28" }),
            "ver",
            "version",
        ),
    ];
    for (idx, (name, arguments, bad_field, valid_field)) in cases.into_iter().enumerate() {
        let resp = client.request(&json!({
            "jsonrpc": "2.0",
            "id": idx + 2,
            "method": "tools/call",
            "params": { "_meta": meta_2026(), "name": name, "arguments": arguments }
        }));
        let msg = if resp["result"]["isError"] == json!(true) {
            resp["result"]["content"][0]["text"].as_str().unwrap()
        } else {
            assert_eq!(resp["error"]["code"], -32602, "{name}: {resp}");
            resp["error"]["message"].as_str().unwrap()
        };
        assert!(
            msg.contains(&format!("unknown field `{bad_field}`")) && msg.contains(valid_field),
            "{name} error must name unknown field `{bad_field}` and valid field `{valid_field}`, got: {msg}"
        );
    }

    // Valid nested `source` object still deserializes cleanly with `deny_unknown_fields`.
    let valid_nested = client.request(&json!({
        "jsonrpc": "2.0",
        "id": 20,
        "method": "tools/call",
        "params": {
            "_meta": meta_2026(),
            "name": "get_item",
            "arguments": {
                "crate": "semver",
                "path": "semver::Version",
                "source": { "type": "registry", "crate": "semver", "version": "1.0.28" }
            }
        }
    }));
    assert!(
        valid_nested.get("error").is_none() && valid_nested["result"]["isError"] != json!(true),
        "valid nested source should succeed: {valid_nested}"
    );

    client.shutdown();
}
