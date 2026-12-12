//! Offline tests for cross-crate re-export following in `get_item`.

mod common;

use common::crate_archive::{crate_archive, sha256_hex};
use common::fixtures::get_item_params;
use common::mock_http::{MockHttp, response};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::ContentBlock;
use rust_docs_mcp::cache::{CacheSlot, DEFAULT_LRU_CAPACITY, DocsCache, write_atomic};
use rust_docs_mcp::cache_tools::SourceParam;
use rust_docs_mcp::docs_rs::{DocsRsClient, Endpoints};
use rust_docs_mcp::domain::CrateName;
use rust_docs_mcp::mcp::McpServer;
use rust_docs_mcp::query::IncludeSection;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

struct MockRegistry {
    http: MockHttp,
    requests: Arc<Mutex<Vec<String>>>,
}

impl MockRegistry {
    fn start(routes: HashMap<String, Vec<u8>>) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs = Arc::clone(&requests);
        let http = MockHttp::start(move |path| {
            reqs.lock().unwrap().push(path.to_owned());
            routes
                .get(path)
                .cloned()
                .unwrap_or_else(|| response("404 Not Found", b""))
        });
        Self { http, requests }
    }

    fn server(&self) -> (TempDir, McpServer) {
        let dir = TempDir::new().unwrap();
        let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
        let endpoints = Endpoints {
            index: self.http.url(),
            docs: self.http.url(),
            archive: self.http.url(),
        };
        let client = DocsRsClient::with_endpoints(endpoints).unwrap();
        (dir, McpServer::new(cache, client))
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

fn index_route(crate_name: &str) -> String {
    let name: CrateName = crate_name.parse().unwrap();
    format!("/{}", name.sparse_index_path())
}

fn docs_route(crate_name: &str, version: &str) -> String {
    format!("/crate/{crate_name}/{version}/json")
}

fn index_line(name: &str, vers: &str, yanked: bool, deps: &str, cksum: Option<&str>) -> String {
    let ck = cksum.map_or(String::new(), |c| format!(r#","cksum":"{c}""#));
    let flat_deps: String = deps.lines().map(str::trim).collect();
    format!(r#"{{"name":"{name}","vers":"{vers}","yanked":{yanked}{ck},"deps":[{flat_deps}]}}"#)
}

fn struct_crate_json(root_ident: &str, struct_name: &str, doc: &str, span: Option<&str>) -> String {
    let span_field = span.unwrap_or("null");
    format!(
        r#"{{
            "root": 0,
            "format_version": 53,
            "index": {{
                "0": {{ "id": 0, "crate_id": 0, "name": "{root_ident}", "visibility": "public", "inner": {{ "module": {{ "is_crate": true, "items": [1] }} }} }},
                "1": {{ "id": 1, "crate_id": 0, "name": "{struct_name}", "visibility": "public", "span": {span_field}, "docs": "{doc}", "inner": {{ "struct": {{ "kind": {{ "unit": null }}, "generics": {{ "params": [], "where_predicates": [] }}, "impls": [] }} }} }}
            }},
            "paths": {{
                "0": {{ "crate_id": 0, "path": ["{root_ident}"], "kind": "module" }},
                "1": {{ "crate_id": 0, "path": ["{root_ident}", "{struct_name}"], "kind": "struct" }}
            }}
        }}"#
    )
}

fn glob_reexport_crate_json(root_ident: &str, target_ident: &str) -> String {
    format!(
        r#"{{
            "root": 0,
            "format_version": 53,
            "index": {{
                "0": {{ "id": 0, "crate_id": 0, "name": "{root_ident}", "visibility": "public", "inner": {{ "module": {{ "is_crate": true, "items": [1] }} }} }},
                "1": {{ "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": {{ "use": {{ "source": "{target_ident}", "name": "{target_ident}", "id": 90, "is_glob": true }} }} }}
            }},
            "paths": {{
                "0": {{ "crate_id": 0, "path": ["{root_ident}"], "kind": "module" }},
                "90": {{ "crate_id": 1, "path": ["{target_ident}"], "kind": "module" }}
            }}
        }}"#
    )
}

#[tokio::test]
async fn glob_named_mixed_and_multi_glob_same_crate_reexports_resolve_with_links() {
    let facade_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "facade", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2, 3, 4, 5, 6, 7] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_builder", "name": "dep_builder", "id": 90, "is_glob": true } } },
            "2": { "id": 2, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_util::stream", "name": "stream", "id": 91, "is_glob": false } } },
            "3": { "id": 3, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_macros::main", "name": "main", "id": 92, "is_glob": false } } },
            "4": { "id": 4, "crate_id": 0, "name": "instrument", "visibility": "public", "docs": "Local instrument module.", "inner": { "module": { "is_crate": false, "items": [] } } },
            "5": { "id": 5, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_macros::instrument", "name": "instrument", "id": 93, "is_glob": false } } },
            "6": { "id": 6, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_util::alpha", "name": "alpha", "id": 94, "is_glob": true } } },
            "7": { "id": 7, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_util::beta", "name": "beta", "id": 95, "is_glob": true } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["facade"], "kind": "module" },
            "4": { "crate_id": 0, "path": ["facade", "instrument"], "kind": "module" },
            "90": { "crate_id": 1, "path": ["dep_builder"], "kind": "module" },
            "91": { "crate_id": 2, "path": ["dep_util", "stream"], "kind": "module" },
            "92": { "crate_id": 3, "path": ["dep_macros", "main"], "kind": "proc_attribute" },
            "93": { "crate_id": 3, "path": ["dep_macros", "instrument"], "kind": "proc_attribute" },
            "94": { "crate_id": 2, "path": ["dep_util", "alpha"], "kind": "module" },
            "95": { "crate_id": 2, "path": ["dep_util", "beta"], "kind": "module" }
        }
    }"#;

    let dep_builder_json = struct_crate_json("dep_builder", "Command", "CLI builder.", None);
    let dep_util_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "dep_util", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 3, 4] } } },
            "1": { "id": 1, "crate_id": 0, "name": "stream", "visibility": "public", "inner": { "module": { "is_crate": false, "items": [2] } } },
            "2": { "id": 2, "crate_id": 0, "name": "StreamExt", "visibility": "public", "docs": "Stream helpers.", "inner": { "trait": { "is_auto": false, "is_unsafe": false, "items": [], "generics": { "params": [], "where_predicates": [] }, "bounds": [], "implementations": [] } } },
            "3": { "id": 3, "crate_id": 0, "name": "alpha", "visibility": "public", "inner": { "module": { "is_crate": false, "items": [] } } },
            "4": { "id": 4, "crate_id": 0, "name": "beta", "visibility": "public", "inner": { "module": { "is_crate": false, "items": [5] } } },
            "5": { "id": 5, "crate_id": 0, "name": "BetaItem", "visibility": "public", "docs": "Second glob.", "inner": { "struct": { "kind": { "unit": null }, "generics": { "params": [], "where_predicates": [] }, "impls": [] } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["dep_util"], "kind": "module" },
            "1": { "crate_id": 0, "path": ["dep_util", "stream"], "kind": "module" },
            "2": { "crate_id": 0, "path": ["dep_util", "stream", "StreamExt"], "kind": "trait" },
            "3": { "crate_id": 0, "path": ["dep_util", "alpha"], "kind": "module" },
            "4": { "crate_id": 0, "path": ["dep_util", "beta"], "kind": "module" },
            "5": { "crate_id": 0, "path": ["dep_util", "beta", "BetaItem"], "kind": "struct" }
        }
    }"#;
    let dep_macros_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "dep_macros", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2] } } },
            "1": { "id": 1, "crate_id": 0, "name": "main", "visibility": "public", "docs": "Entry attribute.", "inner": { "proc_macro": { "kind": "attr", "helpers": [] } } },
            "2": { "id": 2, "crate_id": 0, "name": "instrument", "visibility": "public", "docs": "Span attribute.", "inner": { "proc_macro": { "kind": "attr", "helpers": [] } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["dep_macros"], "kind": "module" },
            "1": { "crate_id": 0, "path": ["dep_macros", "main"], "kind": "proc_attribute" },
            "2": { "crate_id": 0, "path": ["dep_macros", "instrument"], "kind": "proc_attribute" }
        }
    }"#;

    let facade_deps = r#"
        {"name":"dep_builder","req":"^4.6","kind":"normal"},
        {"name":"dep-util","req":"^0.3","kind":"normal"},
        {"name":"dep-macros","req":"^2.0","kind":"normal"}
    "#;
    let mut routes = HashMap::new();
    routes.insert(
        index_route("facade"),
        response(
            "200 OK",
            index_line("facade", "1.0.0", false, facade_deps, None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("facade", "1.0.0"),
        response("200 OK", facade_json.as_bytes()),
    );
    routes.insert(
        index_route("dep_builder"),
        response(
            "200 OK",
            index_line("dep_builder", "4.6.10", false, "", None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("dep_builder", "4.6.10"),
        response("200 OK", dep_builder_json.as_bytes()),
    );
    routes.insert(
        index_route("dep-util"),
        response(
            "200 OK",
            index_line("dep-util", "0.3.5", false, "", None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("dep-util", "0.3.5"),
        response("200 OK", dep_util_json.as_bytes()),
    );
    routes.insert(
        index_route("dep-macros"),
        response(
            "200 OK",
            index_line("dep-macros", "2.1.0", false, "", None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("dep-macros", "2.1.0"),
        response("200 OK", dep_macros_json.as_bytes()),
    );

    let reg = MockRegistry::start(routes);
    let (_dir, server) = reg.server();

    // 1. Glob re-export (`clap::Command` shape) + resource link points to resolved crate.
    let cmd_res = server
        .get_item(Parameters(get_item_params("facade", "facade::Command")))
        .await
        .unwrap();
    let cmd_md = match &cmd_res.content[0] {
        ContentBlock::Text(t) => t.text.as_str(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(
        cmd_md.starts_with(
            "# dep_builder::Command\n\n*struct in dep_builder 4.6.10, re-exported as `facade::Command`*"
        ),
        "got:\n{cmd_md}"
    );
    let uris: Vec<&str> = cmd_res
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::ResourceLink(r) => Some(r.uri.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        uris,
        vec!["rustdoc://dep_builder/4.6.10/item/dep_builder::Command"]
    );

    // 2. Named module re-export (`futures::stream::StreamExt` shape).
    let stream_md = server
        .lookup_item(get_item_params("facade", "facade::stream::StreamExt"))
        .await
        .unwrap();
    assert!(
        stream_md.starts_with(
            "# dep_util::stream::StreamExt\n\n*trait in dep-util 0.3.5, re-exported as `facade::stream::StreamExt`*"
        ),
        "got:\n{stream_md}"
    );

    // 3. Named item re-export (`tokio::main` shape).
    let main_md = server
        .lookup_item(get_item_params("facade", "facade::main"))
        .await
        .unwrap();
    assert!(
        main_md.starts_with(
            "# dep_macros::main\n\n*proc macro in dep-macros 2.1.0, re-exported as `facade::main`*"
        ),
        "got:\n{main_md}"
    );

    // 4. Mixed local module + external proc-macro re-export (`tracing::instrument` shape).
    let inst_res = server
        .get_item(Parameters(get_item_params("facade", "facade::instrument")))
        .await
        .unwrap();
    let inst_md = match &inst_res.content[0] {
        ContentBlock::Text(t) => t.text.as_str(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(
        inst_md.contains("# facade::instrument\n\n*module in facade 1.0.0*"),
        "got:\n{inst_md}"
    );
    assert!(
        inst_md.contains(
            "---\n\n# dep_macros::instrument\n\n*proc macro in dep-macros 2.1.0, re-exported as `facade::instrument`*"
        ),
        "got:\n{inst_md}"
    );
    let inst_uris: Vec<&str> = inst_res
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::ResourceLink(r) => Some(r.uri.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        inst_uris,
        vec![
            "rustdoc://facade/1.0.0/item/facade::instrument",
            "rustdoc://dep-macros/2.1.0/item/dep_macros::instrument",
        ]
    );

    // 5. Multiple globs into different modules of the same crate (`alpha::*` then `beta::*`).
    let beta_md = server
        .lookup_item(get_item_params("facade", "facade::BetaItem"))
        .await
        .unwrap();
    assert!(
        beta_md.starts_with(
            "# dep_util::beta::BetaItem\n\n*struct in dep-util 0.3.5, re-exported as `facade::BetaItem`*"
        ),
        "got:\n{beta_md}"
    );

    // 6. Numeric `#id` lookup on a `use` item stays local (never hops).
    let before = reg.requests().len();
    let by_id = server
        .lookup_item(get_item_params("facade", "#3"))
        .await
        .unwrap();
    assert!(by_id.contains("pub use dep_macros::main;"), "got:\n{by_id}");
    assert_eq!(reg.requests().len(), before);
}

#[tokio::test]
async fn renamed_package_and_semver_selection_picks_newest_matching_non_yanked() {
    let facade_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "facade", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "alias_dep::Thing", "name": "Thing", "id": 90, "is_glob": false } } },
            "2": { "id": 2, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "custom_lib::Other", "name": "Other", "id": 91, "is_glob": false } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["facade"], "kind": "module" },
            "90": { "crate_id": 1, "path": ["real_pkg", "Thing"], "kind": "struct" },
            "91": { "crate_id": 2, "path": ["custom_lib", "Other"], "kind": "struct" }
        }
    }"#;

    let facade_deps = r#"
        {"name":"alias_dep","package":"real-pkg","req":"1.0.0","kind":"normal"},
        {"name":"custom_lib","package":"other-pkg","req":"^0.5","kind":"normal"},
        {"name":"real-pkg","req":"^2.0","kind":"dev"}
    "#;
    let real_index = [
        index_line("real-pkg", "1.0.0", false, "", None),
        index_line("real-pkg", "1.2.0", false, "", None),
        index_line("real-pkg", "1.3.0", true, "", None),
        index_line("real-pkg", "2.0.0", false, "", None),
    ]
    .join("\n");

    let mut routes = HashMap::new();
    routes.insert(
        index_route("facade"),
        response(
            "200 OK",
            index_line("facade", "1.0.0", false, facade_deps, None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("facade", "1.0.0"),
        response("200 OK", facade_json.as_bytes()),
    );
    routes.insert(
        index_route("real-pkg"),
        response("200 OK", real_index.as_bytes()),
    );
    routes.insert(
        docs_route("real-pkg", "1.2.0"),
        response(
            "200 OK",
            struct_crate_json("real_pkg", "Thing", "From 1.2.0.", None).as_bytes(),
        ),
    );
    routes.insert(
        index_route("other-pkg"),
        response(
            "200 OK",
            index_line("other-pkg", "0.5.4", false, "", None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("other-pkg", "0.5.4"),
        response(
            "200 OK",
            struct_crate_json("custom_lib", "Other", "Custom lib name.", None).as_bytes(),
        ),
    );

    let reg = MockRegistry::start(routes);
    let (_dir, server) = reg.server();

    let thing = server
        .lookup_item(get_item_params("facade", "facade::Thing"))
        .await
        .unwrap();
    assert!(
        thing.starts_with(
            "# real_pkg::Thing\n\n*struct in real-pkg 1.2.0, re-exported as `facade::Thing`*"
        ),
        "got:\n{thing}"
    );

    let other = server
        .lookup_item(get_item_params("facade", "facade::Other"))
        .await
        .unwrap();
    assert!(
        other.starts_with(
            "# custom_lib::Other\n\n*struct in other-pkg 0.5.4, re-exported as `facade::Other`*"
        ),
        "got:\n{other}"
    );
}

#[tokio::test]
async fn multi_hop_chain_bounds_at_three_hops_and_cycles_terminate() {
    let mut routes = HashMap::new();
    for (curr, next) in [
        ("hop0", "hop1"),
        ("hop1", "hop2"),
        ("hop2", "hop3"),
        ("hop3", "hop4"),
    ] {
        let dep = format!(r#"{{"name":"{next}","req":"^1.0","kind":"normal"}}"#);
        routes.insert(
            index_route(curr),
            response(
                "200 OK",
                index_line(curr, "1.0.0", false, &dep, None).as_bytes(),
            ),
        );
    }
    routes.insert(
        index_route("hop4"),
        response(
            "200 OK",
            index_line("hop4", "1.0.0", false, "", None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("hop0", "1.0.0"),
        response(
            "200 OK",
            glob_reexport_crate_json("hop0", "hop1").as_bytes(),
        ),
    );
    routes.insert(
        docs_route("hop1", "1.0.0"),
        response(
            "200 OK",
            glob_reexport_crate_json("hop1", "hop2").as_bytes(),
        ),
    );
    routes.insert(
        docs_route("hop2", "1.0.0"),
        response(
            "200 OK",
            glob_reexport_crate_json("hop2", "hop3").as_bytes(),
        ),
    );
    // hop3 defines `ThreeHops` and globs `hop4::*` (which defines `FourHops`).
    let hop3_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "hop3", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2] } } },
            "1": { "id": 1, "crate_id": 0, "name": "ThreeHops", "visibility": "public", "docs": "At depth 3.", "inner": { "struct": { "kind": { "unit": null }, "generics": { "params": [], "where_predicates": [] }, "impls": [] } } },
            "2": { "id": 2, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "hop4", "name": "hop4", "id": 90, "is_glob": true } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["hop3"], "kind": "module" },
            "1": { "crate_id": 0, "path": ["hop3", "ThreeHops"], "kind": "struct" },
            "90": { "crate_id": 1, "path": ["hop4"], "kind": "module" }
        }
    }"#;
    routes.insert(
        docs_route("hop3", "1.0.0"),
        response("200 OK", hop3_json.as_bytes()),
    );
    routes.insert(
        docs_route("hop4", "1.0.0"),
        response(
            "200 OK",
            struct_crate_json("hop4", "FourHops", "Too far.", None).as_bytes(),
        ),
    );

    // Cycle: cyc_a <-> cyc_b
    routes.insert(
        index_route("cyc_a"),
        response(
            "200 OK",
            index_line(
                "cyc_a",
                "1.0.0",
                false,
                r#"{"name":"cyc_b","req":"^1.0","kind":"normal"}"#,
                None,
            )
            .as_bytes(),
        ),
    );
    routes.insert(
        index_route("cyc_b"),
        response(
            "200 OK",
            index_line(
                "cyc_b",
                "1.0.0",
                false,
                r#"{"name":"cyc_a","req":"^1.0","kind":"normal"}"#,
                None,
            )
            .as_bytes(),
        ),
    );
    routes.insert(
        docs_route("cyc_a", "1.0.0"),
        response(
            "200 OK",
            glob_reexport_crate_json("cyc_a", "cyc_b").as_bytes(),
        ),
    );
    routes.insert(
        docs_route("cyc_b", "1.0.0"),
        response(
            "200 OK",
            glob_reexport_crate_json("cyc_b", "cyc_a").as_bytes(),
        ),
    );

    let reg = MockRegistry::start(routes);
    let (_dir, server) = reg.server();

    // 3 hops succeed.
    let three = server
        .lookup_item(get_item_params("hop0", "hop0::ThreeHops"))
        .await
        .unwrap();
    assert!(
        three.starts_with(
            "# hop3::ThreeHops\n\n*struct in hop3 1.0.0, re-exported as `hop0::ThreeHops`*"
        ),
        "got:\n{three}"
    );

    // 4th hop is not followed and falls back to the original hint.
    let four_err = server
        .lookup_item(get_item_params("hop0", "hop0::FourHops"))
        .await
        .unwrap_err()
        .to_string();
    assert!(four_err.contains("`hop1::*`"), "got:\n{four_err}");
    assert!(
        !reg.requests().iter().any(|r| r.contains("hop4")),
        "must not fetch hop4 past max depth 3: {:?}",
        reg.requests()
    );

    // Cycle terminates cleanly and falls back to the original hint without re-fetching cyc_a.
    let cyc_err = server
        .lookup_item(get_item_params("cyc_a", "cyc_a::Missing"))
        .await
        .unwrap_err()
        .to_string();
    assert!(cyc_err.contains("`cyc_b::*`"), "got:\n{cyc_err}");
    let cyc_a_docs = reg
        .requests()
        .iter()
        .filter(|r| *r == "/crate/cyc_a/1.0.0/json")
        .count();
    assert_eq!(cyc_a_docs, 1, "requests: {:?}", reg.requests());
}

#[tokio::test]
async fn hop_failures_stdlib_and_path_sources_fall_back_cleanly() {
    let facade_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "facade", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2, 3, 4] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "no_docs::Item", "name": "Item", "id": 90, "is_glob": false } } },
            "2": { "id": 2, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "too_big::Huge", "name": "Huge", "id": 91, "is_glob": false } } },
            "3": { "id": 3, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "core::fmt::Debug", "name": "Debug", "id": 92, "is_glob": false } } },
            "4": { "id": 4, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "core::fmt", "name": "fmt", "id": 93, "is_glob": true } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["facade"], "kind": "module" },
            "90": { "crate_id": 1, "path": ["no_docs", "Item"], "kind": "struct" },
            "91": { "crate_id": 2, "path": ["too_big", "Huge"], "kind": "struct" },
            "92": { "crate_id": 3, "path": ["core", "fmt", "Debug"], "kind": "trait" },
            "93": { "crate_id": 3, "path": ["core", "fmt"], "kind": "module" }
        }
    }"#;
    let facade_deps = r#"
        {"name":"no_docs","req":"^1.0","kind":"normal"},
        {"name":"too_big","req":"^1.0","kind":"normal"}
    "#;
    let oversized_head =
        b"HTTP/1.1 200 OK\r\nContent-Length: 999999999999\r\nConnection: close\r\n\r\n".to_vec();

    let mut routes = HashMap::new();
    routes.insert(
        index_route("facade"),
        response(
            "200 OK",
            index_line("facade", "1.0.0", false, facade_deps, None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("facade", "1.0.0"),
        response("200 OK", facade_json.as_bytes()),
    );
    routes.insert(
        index_route("no_docs"),
        response(
            "200 OK",
            index_line("no_docs", "1.0.0", false, "", None).as_bytes(),
        ),
    );
    routes.insert(
        index_route("too_big"),
        response(
            "200 OK",
            index_line("too_big", "1.0.0", false, "", None).as_bytes(),
        ),
    );
    routes.insert(docs_route("too_big", "1.0.0"), oversized_head);

    let reg = MockRegistry::start(routes);
    let (dir, server) = reg.server();

    // 1. Target crate missing on docs.rs -> keeps original `pub use` answer, never errors.
    let no_docs = server
        .lookup_item(get_item_params("facade", "facade::Item"))
        .await
        .unwrap();
    assert_eq!(
        no_docs,
        "# facade::Item\n\n*re-export in facade 1.0.0*\n\n```rust\npub use no_docs::Item;\n```"
    );

    // 2. Target crate exceeds byte cap -> keeps original `pub use` answer.
    let too_big = server
        .lookup_item(get_item_params("facade", "facade::Huge"))
        .await
        .unwrap();
    assert_eq!(
        too_big,
        "# facade::Huge\n\n*re-export in facade 1.0.0*\n\n```rust\npub use too_big::Huge;\n```"
    );

    // 3. Stdlib re-export -> zero extra HTTP requests, keeps original answer/stdlib hint.
    let req_before_std = reg.requests().len();
    let std_item = server
        .lookup_item(get_item_params("facade", "facade::Debug"))
        .await
        .unwrap();
    assert!(
        std_item.contains("pub use core::fmt::Debug;"),
        "got:\n{std_item}"
    );
    let std_miss = server
        .lookup_item(get_item_params("facade", "facade::Display"))
        .await
        .unwrap_err()
        .to_string();
    assert!(std_miss.contains("standard library"), "got:\n{std_miss}");
    assert_eq!(reg.requests().len(), req_before_std);

    // 4. Local path source -> zero HTTP requests, keeps today's hint.
    let local_dir = TempDir::new().unwrap();
    let local_canon = local_dir.path().canonicalize().unwrap();
    let slot = CacheSlot::path(&local_canon);
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let slot_dir = cache.slot_dir(&slot);
    write_atomic(
        &slot_dir.join("docs.json"),
        glob_reexport_crate_json("local_facade", "dep_builder").as_bytes(),
    )
    .unwrap();
    write_atomic(
        &slot_dir.join("meta.json"),
        br#"{"crate_name":"local_facade","version":"0.1.0","source":{"kind":"path","path":"/"}}"#,
    )
    .unwrap();

    let req_before_path = reg.requests().len();
    let mut path_params = get_item_params("local_facade", "local_facade::Command");
    path_params.source = Some(SourceParam::Path {
        path: local_canon.display().to_string(),
        crate_name: None,
    });
    let path_err = server
        .lookup_item(path_params)
        .await
        .unwrap_err()
        .to_string();
    assert!(path_err.contains("`dep_builder::*`"), "got:\n{path_err}");
    assert_eq!(reg.requests().len(), req_before_path);
}

#[tokio::test]
async fn include_source_reads_from_resolved_target_crate() {
    let archive = crate_archive(
        "dep_builder-4.6.10",
        &[("src/cmd.rs", "/// Builder entry.\npub struct Command;\n")],
    );
    let cksum = sha256_hex(&archive);
    let dep_json = struct_crate_json(
        "dep_builder",
        "Command",
        "Builder entry.",
        Some(r#"{"filename":"src/cmd.rs","begin":[2,0],"end":[2,19]}"#),
    );
    let facade_deps = r#"{"name":"dep_builder","req":"^4.6","kind":"normal"}"#;

    let mut routes = HashMap::new();
    routes.insert(
        index_route("facade"),
        response(
            "200 OK",
            index_line("facade", "1.0.0", false, facade_deps, None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("facade", "1.0.0"),
        response(
            "200 OK",
            glob_reexport_crate_json("facade", "dep_builder").as_bytes(),
        ),
    );
    routes.insert(
        index_route("dep_builder"),
        response(
            "200 OK",
            index_line("dep_builder", "4.6.10", false, "", Some(&cksum)).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("dep_builder", "4.6.10"),
        response("200 OK", dep_json.as_bytes()),
    );
    routes.insert(
        "/dep_builder/dep_builder-4.6.10.crate".to_owned(),
        response("200 OK", &archive),
    );

    let reg = MockRegistry::start(routes);
    let (_dir, server) = reg.server();

    let mut params = get_item_params("facade", "facade::Command");
    params.include = Some(vec![IncludeSection::Signature, IncludeSection::Source]);
    let md = server.lookup_item(params).await.unwrap();
    assert!(
        md.starts_with(
            "# dep_builder::Command\n\n*struct in dep_builder 4.6.10, re-exported as `facade::Command`*"
        ),
        "got:\n{md}"
    );
    assert!(md.contains("pub struct Command;"), "missing source:\n{md}");
    assert!(md.contains("src/cmd.rs"), "missing source path:\n{md}");
}
