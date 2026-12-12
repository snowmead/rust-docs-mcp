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
use rust_docs_mcp::domain::{CrateName, CrateVersion};
use rust_docs_mcp::mcp::McpServer;
use rust_docs_mcp::query::IncludeSection;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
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
        let server = self.server_with_dir(dir.path());
        (dir, server)
    }

    fn server_with_dir(&self, dir: &Path) -> McpServer {
        let cache = DocsCache::new(dir.to_path_buf(), DEFAULT_LRU_CAPACITY);
        let endpoints = Endpoints {
            index: self.http.url(),
            docs: self.http.url(),
            archive: self.http.url(),
        };
        let client = DocsRsClient::with_endpoints(endpoints).unwrap();
        McpServer::new(cache, client)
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

    // 1. Glob re-export (`clap::Command` shape): title is asked path, subtitle names defining crate, resource link points to resolved crate.
    let cmd_res = server
        .get_item(Parameters(get_item_params("facade", "facade::Command")))
        .await
        .unwrap();
    let cmd_md = match &cmd_res.content[0] {
        ContentBlock::Text(t) => t.text.as_str(),
        other => panic!("expected text content, got {other:?}"),
    };
    assert!(
        cmd_md.starts_with("# facade::Command\n\n*struct re-exported from dep_builder 4.6.10*"),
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
        stream_md
            .starts_with("# facade::stream::StreamExt\n\n*trait re-exported from dep-util 0.3.5*"),
        "got:\n{stream_md}"
    );

    // 3. Named item re-export (`tokio::main` shape).
    let main_md = server
        .lookup_item(get_item_params("facade", "facade::main"))
        .await
        .unwrap();
    assert!(
        main_md.starts_with("# facade::main\n\n*proc macro re-exported from dep-macros 2.1.0*"),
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
            "---\n\n# facade::instrument\n\n*proc macro re-exported from dep-macros 2.1.0*"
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
        beta_md.starts_with("# facade::BetaItem\n\n*struct re-exported from dep-util 0.3.5*"),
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
async fn renamed_package_and_exact_pin_satisfy_all_normal_dep_records() {
    let facade_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "facade", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "alias_dep::Thing", "name": "Thing", "id": 90, "is_glob": false } } },
            "2": { "id": 2, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_derive::Serialize", "name": "Serialize", "id": 91, "is_glob": false } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["facade"], "kind": "module" },
            "90": { "crate_id": 1, "path": ["real_pkg", "Thing"], "kind": "struct" },
            "91": { "crate_id": 2, "path": ["dep_derive", "Serialize"], "kind": "proc_derive" }
        }
    }"#;

    // `dep_derive` has both an unconditional `^1` record and a `cfg(any())` `=1.0.219` pin
    // (the `serde 1.0.219` workspace-pin shape). Resolution must satisfy all normal records
    // and pick `1.0.219`, not `1.0.230`.
    let facade_deps = r#"
        {"name":"alias_dep","package":"real-pkg","req":"1.0.0","kind":"normal"},
        {"name":"real-pkg","req":"^2.0","kind":"dev"},
        {"name":"dep_derive","req":"^1","kind":"normal","target":null},
        {"name":"dep_derive","req":"=1.0.219","kind":"normal","target":"cfg(any())"}
    "#;
    let real_index = [
        index_line("real-pkg", "1.0.0", false, "", None),
        index_line("real-pkg", "1.2.0", false, "", None),
        index_line("real-pkg", "1.3.0", true, "", None),
        index_line("real-pkg", "2.0.0", false, "", None),
    ]
    .join("\n");
    let derive_index = [
        index_line("dep_derive", "1.0.219", false, "", None),
        index_line("dep_derive", "1.0.230", false, "", None),
    ]
    .join("\n");
    let derive_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "dep_derive", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1] } } },
            "1": { "id": 1, "crate_id": 0, "name": "Serialize", "visibility": "public", "docs": "Pinned 1.0.219 derive.", "inner": { "proc_macro": { "kind": "derive", "helpers": [] } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["dep_derive"], "kind": "module" },
            "1": { "crate_id": 0, "path": ["dep_derive", "Serialize"], "kind": "proc_derive" }
        }
    }"#;

    let mut routes = HashMap::new();
    routes.insert(
        index_route("facade"),
        response(
            "200 OK",
            index_line("facade", "1.0.219", false, facade_deps, None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("facade", "1.0.219"),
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
        index_route("dep_derive"),
        response("200 OK", derive_index.as_bytes()),
    );
    routes.insert(
        docs_route("dep_derive", "1.0.219"),
        response("200 OK", derive_json.as_bytes()),
    );

    let reg = MockRegistry::start(routes);
    let (_dir, server) = reg.server();

    let thing = server
        .lookup_item(get_item_params("facade", "facade::Thing"))
        .await
        .unwrap();
    assert!(
        thing.starts_with("# facade::Thing\n\n*struct re-exported from real-pkg 1.2.0*"),
        "got:\n{thing}"
    );

    let pinned = server
        .lookup_item(get_item_params("facade", "facade::Serialize"))
        .await
        .unwrap();
    assert!(
        pinned
            .starts_with("# facade::Serialize\n\n*proc macro re-exported from dep_derive 1.0.219*"),
        "got:\n{pinned}"
    );
}

#[tokio::test]
async fn hop_with_local_and_external_match_follows_external_use_too() {
    // `bevy::ecs::system::SystemParam` shape:
    // `facade` globs `mid::*`; `mid` globs `ecs::*`; `ecs` defines `trait SystemParam` AND
    // `pub use ecs_macros::SystemParam;`. Hop 2 must return BOTH the trait and the derive macro.
    let ecs_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "ecs", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2] } } },
            "1": { "id": 1, "crate_id": 0, "name": "SystemParam", "visibility": "public", "docs": "Param trait.", "inner": { "trait": { "is_auto": false, "is_unsafe": false, "items": [], "generics": { "params": [], "where_predicates": [] }, "bounds": [], "implementations": [] } } },
            "2": { "id": 2, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "ecs_macros::SystemParam", "name": "SystemParam", "id": 90, "is_glob": false } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["ecs"], "kind": "module" },
            "1": { "crate_id": 0, "path": ["ecs", "SystemParam"], "kind": "trait" },
            "90": { "crate_id": 1, "path": ["ecs_macros", "SystemParam"], "kind": "proc_derive" }
        }
    }"#;
    let ecs_macros_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "ecs_macros", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1] } } },
            "1": { "id": 1, "crate_id": 0, "name": "SystemParam", "visibility": "public", "docs": "Param derive.", "inner": { "proc_macro": { "kind": "derive", "helpers": [] } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["ecs_macros"], "kind": "module" },
            "1": { "crate_id": 0, "path": ["ecs_macros", "SystemParam"], "kind": "proc_derive" }
        }
    }"#;

    let mut routes = HashMap::new();
    for (curr, dep) in [
        ("facade", r#"{"name":"mid","req":"^1.0","kind":"normal"}"#),
        ("mid", r#"{"name":"ecs","req":"^1.0","kind":"normal"}"#),
        (
            "ecs",
            r#"{"name":"ecs_macros","req":"^1.0","kind":"normal"}"#,
        ),
        ("ecs_macros", ""),
    ] {
        routes.insert(
            index_route(curr),
            response(
                "200 OK",
                index_line(curr, "1.0.0", false, dep, None).as_bytes(),
            ),
        );
    }
    routes.insert(
        docs_route("facade", "1.0.0"),
        response(
            "200 OK",
            glob_reexport_crate_json("facade", "mid").as_bytes(),
        ),
    );
    routes.insert(
        docs_route("mid", "1.0.0"),
        response("200 OK", glob_reexport_crate_json("mid", "ecs").as_bytes()),
    );
    routes.insert(
        docs_route("ecs", "1.0.0"),
        response("200 OK", ecs_json.as_bytes()),
    );
    routes.insert(
        docs_route("ecs_macros", "1.0.0"),
        response("200 OK", ecs_macros_json.as_bytes()),
    );

    let reg = MockRegistry::start(routes);
    let (_dir, server) = reg.server();

    let md = server
        .lookup_item(get_item_params("facade", "facade::SystemParam"))
        .await
        .unwrap();
    assert!(
        md.contains("# facade::SystemParam\n\n*trait re-exported from ecs 1.0.0*"),
        "missing trait:\n{md}"
    );
    assert!(
        md.contains(
            "---\n\n# facade::SystemParam\n\n*proc macro re-exported from ecs_macros 1.0.0*"
        ),
        "missing derive macro:\n{md}"
    );
}

#[tokio::test]
async fn multi_hop_chain_bounds_depth_and_attempts_and_cycles_terminate() {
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
    for (curr, next) in [("cyc_a", "cyc_b"), ("cyc_b", "cyc_a")] {
        let dep = format!(r#"{{"name":"{next}","req":"^1.0","kind":"normal"}}"#);
        routes.insert(
            index_route(curr),
            response(
                "200 OK",
                index_line(curr, "1.0.0", false, &dep, None).as_bytes(),
            ),
        );
        routes.insert(
            docs_route(curr, "1.0.0"),
            response("200 OK", glob_reexport_crate_json(curr, next).as_bytes()),
        );
    }

    // Attempt budget: 10 glob re-exports (`wide_1`..`wide_10`), only `wide_10` has `LateItem`.
    // Attempt cap (8) must stop before fetching `wide_9` or `wide_10`.
    let mut wide_items = Vec::new();
    let mut wide_index_entries = Vec::new();
    let mut wide_paths = Vec::new();
    let mut wide_deps = Vec::new();
    for i in 1..=10 {
        let dep = format!("wide_{i}");
        wide_items.push(i.to_string());
        wide_index_entries.push(format!(
            r#""{i}": {{ "id": {i}, "crate_id": 0, "name": null, "visibility": "public", "inner": {{ "use": {{ "source": "{dep}", "name": "{dep}", "id": {}, "is_glob": true }} }} }}"#,
            100 + i
        ));
        wide_paths.push(format!(
            r#""{}": {{ "crate_id": {i}, "path": ["{dep}"], "kind": "module" }}"#,
            100 + i
        ));
        wide_deps.push(format!(
            r#"{{"name":"{dep}","req":"^1.0","kind":"normal"}}"#
        ));
        routes.insert(
            index_route(&dep),
            response(
                "200 OK",
                index_line(&dep, "1.0.0", false, "", None).as_bytes(),
            ),
        );
        let item_name = if i == 10 { "LateItem" } else { "Other" };
        routes.insert(
            docs_route(&dep, "1.0.0"),
            response(
                "200 OK",
                struct_crate_json(&dep, item_name, "Wide dep.", None).as_bytes(),
            ),
        );
    }
    let wide_json = format!(
        r#"{{
            "root": 0,
            "format_version": 53,
            "index": {{
                "0": {{ "id": 0, "crate_id": 0, "name": "wide", "visibility": "public", "inner": {{ "module": {{ "is_crate": true, "items": [{}] }} }} }},
                {}
            }},
            "paths": {{
                "0": {{ "crate_id": 0, "path": ["wide"], "kind": "module" }},
                {}
            }}
        }}"#,
        wide_items.join(","),
        wide_index_entries.join(","),
        wide_paths.join(","),
    );
    routes.insert(
        index_route("wide"),
        response(
            "200 OK",
            index_line("wide", "1.0.0", false, &wide_deps.join(","), None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("wide", "1.0.0"),
        response("200 OK", wide_json.as_bytes()),
    );

    let reg = MockRegistry::start(routes);
    let (_dir, server) = reg.server();

    // 1. 3 hops succeed.
    let three = server
        .lookup_item(get_item_params("hop0", "hop0::ThreeHops"))
        .await
        .unwrap();
    assert!(
        three.starts_with("# hop0::ThreeHops\n\n*struct re-exported from hop3 1.0.0*"),
        "got:\n{three}"
    );

    // 2. 4th hop is not followed and falls back to the original hint.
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

    // 3. Cycle terminates cleanly and falls back to the original hint without re-fetching cyc_a.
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

    // 4. Attempt cap stops after 8 dep loads and never fetches `wide_9` or `wide_10`.
    let wide_err = server
        .lookup_item(get_item_params("wide", "wide::LateItem"))
        .await
        .unwrap_err()
        .to_string();
    assert!(wide_err.contains("`wide_1::*`"), "got:\n{wide_err}");
    assert!(
        !reg.requests()
            .iter()
            .any(|r| r.contains("wide_9") || r.contains("wide_10")),
        "attempt cap should stop before wide_9/wide_10: {:?}",
        reg.requests()
    );
}

#[tokio::test]
async fn warm_cache_resolves_offline_and_remembers_index_and_docs_failures() {
    let mut routes = HashMap::new();
    let facade_deps = r#"{"name":"dep_builder","req":"^4.6","kind":"normal"}"#;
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
            index_line("dep_builder", "4.6.10", false, "", None).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("dep_builder", "4.6.10"),
        response(
            "200 OK",
            struct_crate_json("dep_builder", "Command", "CLI builder.", None).as_bytes(),
        ),
    );

    let reg = MockRegistry::start(routes);
    let (dir, server) = reg.server();

    // 1. Warm the cache by resolving `facade::Command` once (persists `deps.json` beside `docs.json`).
    let cold = server
        .lookup_item(get_item_params("facade", "facade::Command"))
        .await
        .unwrap();
    assert!(
        cold.starts_with("# facade::Command\n\n*struct re-exported from dep_builder 4.6.10*"),
        "got:\n{cold}"
    );

    // 2. Fresh `McpServer` over the same cache dir with an all-404 network resolves with ZERO HTTP requests.
    let offline = MockRegistry::start(HashMap::new());
    let offline_server = offline.server_with_dir(dir.path());
    let warm = offline_server
        .lookup_item(get_item_params("facade", "facade::Command"))
        .await
        .unwrap();
    assert_eq!(warm, cold);
    assert!(
        offline.requests().is_empty(),
        "warm cached lookup must make 0 network requests, got: {:?}",
        offline.requests()
    );

    // 3. Pre-cached crate WITHOUT `deps.json` + failing index: makes 1 index request, remembers failure, falls back cleanly.
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let pre_name: CrateName = "precached".parse().unwrap();
    let pre_ver = CrateVersion::new("0.1.0".parse().unwrap());
    let pre_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "precached", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "missing_dep::Item", "name": "Item", "id": 90, "is_glob": false } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["precached"], "kind": "module" },
            "90": { "crate_id": 1, "path": ["missing_dep", "Item"], "kind": "struct" }
        }
    }"#;
    write_atomic(
        &cache.crate_json_path(&pre_name, &pre_ver),
        pre_json.as_bytes(),
    )
    .unwrap();

    let first = offline_server
        .lookup_item(get_item_params("precached", "precached::Item"))
        .await
        .unwrap();
    assert!(
        first.contains("pub use missing_dep::Item;"),
        "got:\n{first}"
    );
    let reqs_after_first = offline.requests().len();
    assert_eq!(reqs_after_first, 1, "requests: {:?}", offline.requests());

    let second = offline_server
        .lookup_item(get_item_params("precached", "precached::Item"))
        .await
        .unwrap();
    assert_eq!(second, first);
    assert_eq!(
        offline.requests().len(),
        reqs_after_first,
        "failed index fetch must be remembered for the process: {:?}",
        offline.requests()
    );

    // 4. Batch of 25 typos against a dep whose docs.rs fails makes only 1 docs.rs request.
    let mut bad_routes = HashMap::new();
    bad_routes.insert(
        index_route("broken"),
        response(
            "200 OK",
            index_line(
                "broken",
                "1.0.0",
                false,
                r#"{"name":"no_docs","req":"^1.0","kind":"normal"}"#,
                None,
            )
            .as_bytes(),
        ),
    );
    bad_routes.insert(
        docs_route("broken", "1.0.0"),
        response(
            "200 OK",
            glob_reexport_crate_json("broken", "no_docs").as_bytes(),
        ),
    );
    bad_routes.insert(
        index_route("no_docs"),
        response(
            "200 OK",
            index_line("no_docs", "1.0.0", false, "", None).as_bytes(),
        ),
    );
    let bad_reg = MockRegistry::start(bad_routes);
    let (_dir2, bad_server) = bad_reg.server();
    let mut batch = get_item_params("broken", "broken::Missing0");
    batch.path = None;
    batch.items = Some((0..25).map(|i| format!("broken::Missing{i}")).collect());
    let _ = bad_server.lookup_item(batch).await.unwrap_err();
    let no_docs_fetches = bad_reg
        .requests()
        .iter()
        .filter(|r| *r == "/crate/no_docs/1.0.0/json")
        .count();
    assert_eq!(
        no_docs_fetches,
        1,
        "25 typos must only try failed dep docs once: {:?}",
        bad_reg.requests()
    );
}

#[tokio::test]
async fn batch_source_only_preserves_one_error_block_per_target_and_reads_reexport_source() {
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

    // `facade` has:
    // - `facade::dual`: two local items, one with readable span and one with missing span (`src/missing.rs`)
    // - `facade::Command`: glob re-exported from `dep_builder` (readable span in `dep_builder`'s archive)
    let facade_archive = crate_archive("facade-1.0.0", &[("src/lib.rs", "pub fn dual() {}\n")]);
    let facade_cksum = sha256_hex(&facade_archive);
    let facade_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "facade", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2, 3] } } },
            "1": { "id": 1, "crate_id": 0, "name": "dual", "visibility": "public", "span": {"filename":"src/lib.rs","begin":[1,0],"end":[1,16]}, "inner": { "function": { "sig": { "inputs": [], "output": null, "is_c_variadic": false }, "generics": { "params": [], "where_predicates": [] }, "header": { "is_const": false, "is_unsafe": false, "is_async": false, "abi": "Rust" }, "has_body": true } } },
            "2": { "id": 2, "crate_id": 0, "name": "dual", "visibility": "public", "span": {"filename":"src/missing.rs","begin":[1,0],"end":[1,10]}, "inner": { "module": { "is_crate": false, "items": [] } } },
            "3": { "id": 3, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_builder", "name": "dep_builder", "id": 90, "is_glob": true } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["facade"], "kind": "module" },
            "1": { "crate_id": 0, "path": ["facade", "dual"], "kind": "function" },
            "2": { "crate_id": 0, "path": ["facade", "dual"], "kind": "module" },
            "90": { "crate_id": 1, "path": ["dep_builder"], "kind": "module" }
        }
    }"#;

    let facade_deps = r#"{"name":"dep_builder","req":"^4.6","kind":"normal"}"#;
    let mut routes = HashMap::new();
    routes.insert(
        index_route("facade"),
        response(
            "200 OK",
            index_line("facade", "1.0.0", false, facade_deps, Some(&facade_cksum)).as_bytes(),
        ),
    );
    routes.insert(
        docs_route("facade", "1.0.0"),
        response("200 OK", facade_json.as_bytes()),
    );
    routes.insert(
        "/facade/facade-1.0.0.crate".to_owned(),
        response("200 OK", &facade_archive),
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

    // Batch with `include: ["source"]` only: `facade::dual` has 1 readable + 1 missing span,
    // so it must emit ONE error block (no surviving `pub fn dual` block!), followed by `facade::Command`.
    let mut params = get_item_params("facade", "facade::dual");
    params.path = None;
    params.items = Some(vec![
        "facade::dual".to_owned(),
        "facade::Command".to_owned(),
    ]);
    params.include = Some(vec![IncludeSection::Source]);
    let md = server.lookup_item(params).await.unwrap();
    let sections: Vec<&str> = md.split("\n\n---\n\n").collect();
    assert_eq!(
        sections.len(),
        2,
        "expected 1 error block + 1 ok block:\n{md}"
    );
    assert!(
        sections[0].starts_with("# facade::dual\n\n*Error:"),
        "expected single error block for dual:\n{}",
        sections[0]
    );
    assert!(
        !sections[0].contains("pub fn dual"),
        "surviving item must not leak on source-only target error:\n{}",
        sections[0]
    );
    assert!(
        sections[1]
            .starts_with("# facade::Command\n\n*struct re-exported from dep_builder 4.6.10*"),
        "got:\n{}",
        sections[1]
    );
    assert!(
        sections[1].contains("pub struct Command;"),
        "got:\n{}",
        sections[1]
    );
    assert!(sections[1].contains("src/cmd.rs"), "got:\n{}", sections[1]);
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

    let no_docs = server
        .lookup_item(get_item_params("facade", "facade::Item"))
        .await
        .unwrap();
    assert_eq!(
        no_docs,
        "# facade::Item\n\n*re-export in facade 1.0.0*\n\n```rust\npub use no_docs::Item;\n```"
    );

    let too_big = server
        .lookup_item(get_item_params("facade", "facade::Huge"))
        .await
        .unwrap();
    assert_eq!(
        too_big,
        "# facade::Huge\n\n*re-export in facade 1.0.0*\n\n```rust\npub use too_big::Huge;\n```"
    );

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
async fn transport_failure_ends_walk_on_first_dep() {
    let facade_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "facade", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2, 3, 4] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_a", "name": "dep_a", "id": 91, "is_glob": true } } },
            "2": { "id": 2, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_b", "name": "dep_b", "id": 92, "is_glob": true } } },
            "3": { "id": 3, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_c", "name": "dep_c", "id": 93, "is_glob": true } } },
            "4": { "id": 4, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_d", "name": "dep_d", "id": 94, "is_glob": true } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["facade"], "kind": "module" },
            "91": { "crate_id": 1, "path": ["dep_a"], "kind": "module" },
            "92": { "crate_id": 2, "path": ["dep_b"], "kind": "module" },
            "93": { "crate_id": 3, "path": ["dep_c"], "kind": "module" },
            "94": { "crate_id": 4, "path": ["dep_d"], "kind": "module" }
        }
    }"#;
    let deps_json = index_line(
        "facade",
        "1.0.0",
        false,
        r#"
            {"name":"dep_a","req":"^1.0","kind":"normal"},
            {"name":"dep_b","req":"^1.0","kind":"normal"},
            {"name":"dep_c","req":"^1.0","kind":"normal"},
            {"name":"dep_d","req":"^1.0","kind":"normal"}
        "#,
        None,
    );

    // Every request gets an abrupt connection close -> transport error (`SourceError::HttpRequest`).
    let reqs = Arc::new(Mutex::new(Vec::new()));
    let reqs_c = Arc::clone(&reqs);
    let http = MockHttp::start(move |path| {
        reqs_c.lock().unwrap().push(path.to_owned());
        Vec::new()
    });

    let dir = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name: CrateName = "facade".parse().unwrap();
    let ver = CrateVersion::new("1.0.0".parse().unwrap());
    let json_path = cache.crate_json_path(&name, &ver);
    write_atomic(&json_path, facade_json.as_bytes()).unwrap();
    write_atomic(&json_path.with_file_name("deps.json"), deps_json.as_bytes()).unwrap();

    let endpoints = Endpoints {
        index: http.url(),
        docs: http.url(),
        archive: http.url(),
    };
    let server = McpServer::new(cache, DocsRsClient::with_endpoints(endpoints).unwrap());
    let mut params = get_item_params("facade", "facade::DoesNotExist");
    params.version = Some("1.0.0".to_owned());
    let err = server.lookup_item(params).await.unwrap_err().to_string();
    assert!(err.contains("`dep_a::*`"), "got:\n{err}");
    // Walk must stop on the first dependency's transport failure (never touching dep_b..dep_d).
    assert_eq!(
        reqs.lock().unwrap().len(),
        1,
        "expected exactly 1 request, got {:?}",
        reqs.lock().unwrap()
    );

    // A batch of 8 typos on a fresh server during a transport failure must ALSO make only
    // 1 connection attempt across the entire call (remembered batch-wide).
    let reqs_batch = Arc::new(Mutex::new(Vec::new()));
    let reqs_batch_c = Arc::clone(&reqs_batch);
    let http_batch = MockHttp::start(move |path| {
        reqs_batch_c.lock().unwrap().push(path.to_owned());
        Vec::new()
    });
    let batch_cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let batch_endpoints = Endpoints {
        index: http_batch.url(),
        docs: http_batch.url(),
        archive: http_batch.url(),
    };
    let batch_server = McpServer::new(
        batch_cache,
        DocsRsClient::with_endpoints(batch_endpoints).unwrap(),
    );
    let mut batch_params = get_item_params("facade", "facade::Typo0");
    batch_params.version = Some("1.0.0".to_owned());
    batch_params.path = None;
    batch_params.items = Some((0..8).map(|i| format!("facade::Typo{i}")).collect());
    let batch_err = batch_server
        .lookup_item(batch_params)
        .await
        .unwrap_err()
        .to_string();
    assert!(batch_err.contains("`dep_a::*`"), "got:\n{batch_err}");
    assert_eq!(
        reqs_batch.lock().unwrap().len(),
        1,
        "batch of 8 typos during transport failure must make 1 connection attempt, got {:?}",
        reqs_batch.lock().unwrap()
    );
}

#[tokio::test]
async fn busy_slot_lock_skips_deps_write_without_waiting() {
    let clap_json = glob_reexport_crate_json("clap", "clap_builder");
    let clap_idx = index_line(
        "clap",
        "4.6.10",
        false,
        r#"{"name":"clap_builder","req":"=4.6.10","kind":"normal"}"#,
        None,
    );
    let builder_idx = index_line("clap_builder", "4.6.10", false, "", None);
    let builder_json = struct_crate_json("clap_builder", "Command", "CLI builder.", None);

    let mut routes = HashMap::new();
    routes.insert(index_route("clap"), response("200 OK", clap_idx.as_bytes()));
    routes.insert(
        docs_route("clap", "4.6.10"),
        response("200 OK", clap_json.as_bytes()),
    );
    routes.insert(
        index_route("clap_builder"),
        response("200 OK", builder_idx.as_bytes()),
    );
    routes.insert(
        docs_route("clap_builder", "4.6.10"),
        response("200 OK", builder_json.as_bytes()),
    );

    let reg = MockRegistry::start(routes);
    let dir = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name: CrateName = "clap".parse().unwrap();
    let ver = CrateVersion::new("4.6.10".parse().unwrap());
    let json_path = cache.crate_json_path(&name, &ver);
    write_atomic(&json_path, clap_json.as_bytes()).unwrap();

    // Hold the cross-process slot lock for `clap 4.6.10` while resolving `clap::Command`.
    let locks_dir = dir.path().join("locks");
    std::fs::create_dir_all(&locks_dir).unwrap();
    let tag_hash = &sha256_hex(b"r\x00clap\x004.6.10")[..32];
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks_dir.join(format!("slot-{tag_hash}.lock")))
        .unwrap();
    lock_file.lock().unwrap();

    let server = reg.server_with_dir(dir.path());
    let mut params = get_item_params("clap", "clap::Command");
    params.version = Some("4.6.10".to_owned());
    let md = tokio::time::timeout(Duration::from_secs(2), server.lookup_item(params.clone()))
        .await
        .expect("lookup must not wait on a busy slot lock")
        .unwrap();
    assert!(
        md.starts_with("# clap::Command\n\n*struct re-exported from clap_builder 4.6.10*"),
        "got:\n{md}"
    );
    assert!(
        !json_path.with_file_name("deps.json").exists(),
        "deps.json write must be skipped while slot lock is held"
    );

    // Release lock -> a fresh process writes deps.json on the next lookup.
    drop(lock_file);
    let server2 = reg.server_with_dir(dir.path());
    server2.lookup_item(params).await.unwrap();
    assert!(
        json_path.with_file_name("deps.json").is_file(),
        "next lookup after lock release must persist deps.json"
    );
}

#[tokio::test]
async fn batch_cached_hops_resolve_after_transport_failure_in_either_order() {
    let facade_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "facade", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2, 3] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_uncached", "name": "uncached", "id": 91, "is_glob": false } } },
            "2": { "id": 2, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_hooks", "name": "hooks", "id": 92, "is_glob": false } } },
            "3": { "id": 3, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_html", "name": "html", "id": 93, "is_glob": false } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["facade"], "kind": "module" },
            "91": { "crate_id": 1, "path": ["dep_uncached"], "kind": "module" },
            "92": { "crate_id": 2, "path": ["dep_hooks"], "kind": "module" },
            "93": { "crate_id": 3, "path": ["dep_html"], "kind": "module" }
        }
    }"#;
    let deps_json = index_line(
        "facade",
        "1.0.0",
        false,
        r#"
            {"name":"dep_uncached","req":"^1.0","kind":"normal"},
            {"name":"dep_hooks","req":"^1.0","kind":"normal"},
            {"name":"dep_html","req":"^1.0","kind":"normal"}
        "#,
        None,
    );
    let hooks_json = struct_crate_json("dep_hooks", "use_memo", "Memo hook.", None);
    let html_json = struct_crate_json("dep_html", "MouseEvent", "Mouse event.", None);

    let dir = TempDir::new().unwrap();
    let seed = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let ver = CrateVersion::new("1.0.0".parse().unwrap());
    let facade_path = seed.crate_json_path(&"facade".parse().unwrap(), &ver);
    write_atomic(&facade_path, facade_json.as_bytes()).unwrap();
    write_atomic(
        &facade_path.with_file_name("deps.json"),
        deps_json.as_bytes(),
    )
    .unwrap();
    write_atomic(
        &seed.crate_json_path(&"dep_hooks".parse().unwrap(), &ver),
        hooks_json.as_bytes(),
    )
    .unwrap();
    write_atomic(
        &seed.crate_json_path(&"dep_html".parse().unwrap(), &ver),
        html_json.as_bytes(),
    )
    .unwrap();

    for order in [
        [
            "facade::uncached::Missing",
            "facade::hooks::use_memo",
            "facade::html::MouseEvent",
        ],
        [
            "facade::hooks::use_memo",
            "facade::html::MouseEvent",
            "facade::uncached::Missing",
        ],
    ] {
        let reqs = Arc::new(Mutex::new(Vec::new()));
        let reqs_c = Arc::clone(&reqs);
        let http = MockHttp::start(move |path| {
            reqs_c.lock().unwrap().push(path.to_owned());
            Vec::new()
        });
        let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
        let endpoints = Endpoints {
            index: http.url(),
            docs: http.url(),
            archive: http.url(),
        };
        let server = McpServer::new(cache, DocsRsClient::with_endpoints(endpoints).unwrap());
        let mut params = get_item_params("facade", order[0]);
        params.version = Some("1.0.0".to_owned());
        params.path = None;
        params.items = Some(order.iter().map(|s| (*s).to_owned()).collect());

        let md = server.lookup_item(params).await.unwrap();
        assert!(
            md.contains("# facade::hooks::use_memo\n\n*struct re-exported from dep_hooks 1.0.0*"),
            "order={order:?}\ngot:\n{md}"
        );
        assert!(
            md.contains("# facade::html::MouseEvent\n\n*struct re-exported from dep_html 1.0.0*"),
            "order={order:?}\ngot:\n{md}"
        );
        assert!(
            md.contains("# facade::uncached::Missing\n\n*Error:"),
            "order={order:?}\ngot:\n{md}"
        );
        assert_eq!(
            reqs.lock().unwrap().len(),
            1,
            "order={order:?} must make exactly 1 connection attempt, got {:?}",
            reqs.lock().unwrap()
        );
    }
}

#[tokio::test]
async fn no_docs_dep_remembered_on_disk_across_processes_and_recovers() {
    let facade_json = glob_reexport_crate_json("facade", "lazy_dep");
    let facade_deps = r#"{"name":"lazy_dep","req":"^0.55","kind":"normal"}"#;
    let dep_json = struct_crate_json("lazy_dep", "LazyFrame", "Lazy frame.", None);
    let docs_ready = Arc::new(AtomicBool::new(false));
    let docs_ready_c = Arc::clone(&docs_ready);
    let reqs = Arc::new(Mutex::new(Vec::new()));
    let reqs_c = Arc::clone(&reqs);

    let f_idx = index_line("facade", "0.55.2", false, facade_deps, None);
    let d_idx = index_line("lazy_dep", "0.55.2", false, "", None);
    let http = MockHttp::start(move |path| {
        reqs_c.lock().unwrap().push(path.to_owned());
        if path == index_route("facade") {
            response("200 OK", f_idx.as_bytes())
        } else if path == docs_route("facade", "0.55.2") {
            response("200 OK", facade_json.as_bytes())
        } else if path == index_route("lazy_dep") {
            response("200 OK", d_idx.as_bytes())
        } else if path == docs_route("lazy_dep", "0.55.2") {
            if docs_ready_c.load(Ordering::SeqCst) {
                response("200 OK", dep_json.as_bytes())
            } else {
                response("404 Not Found", b"")
            }
        } else {
            response("404 Not Found", b"")
        }
    });

    let dir = TempDir::new().unwrap();
    let make_server = |ttl: Duration| {
        let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
        let endpoints = Endpoints {
            index: http.url(),
            docs: http.url(),
            archive: http.url(),
        };
        let client = DocsRsClient::with_endpoints(endpoints)
            .unwrap()
            .with_failure_ttl(ttl);
        McpServer::new(cache, client)
    };

    // Process 1: `lazy_dep` has no docs on docs.rs -> falls back and writes `no-docs` on disk.
    let s1 = make_server(Duration::from_millis(80));
    let err1 = s1
        .lookup_item(get_item_params("facade", "facade::DoesNotExist"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err1.contains("`lazy_dep::*`"), "got:\n{err1}");
    assert!(dir.path().join("crates/lazy_dep/0.55.2/no-docs").is_file());

    // Process 2 (fresh McpServer, same cache dir, within TTL): 0 index + 0 docs.rs requests!
    let before_p2 = reqs.lock().unwrap().len();
    let s2 = make_server(Duration::from_secs(300));
    let err2 = s2
        .lookup_item(get_item_params("facade", "facade::DoesNotExist"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err2.contains("`lazy_dep::*`"), "got:\n{err2}");
    assert_eq!(
        reqs.lock().unwrap().len(),
        before_p2,
        "warm new process must make 0 requests while no-docs marker is fresh"
    );

    // Once TTL expires and docs appear on docs.rs, a new process resolves it cleanly.
    docs_ready.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let s3 = make_server(Duration::from_millis(80));
    let ok = s3
        .lookup_item(get_item_params("facade", "facade::LazyFrame"))
        .await
        .unwrap();
    assert!(
        ok.starts_with("# facade::LazyFrame\n\n*struct re-exported from lazy_dep 0.55.2*"),
        "got:\n{ok}"
    );
}

#[tokio::test]
async fn remembered_index_and_dep_failures_recover_after_ttl_in_one_process() {
    let clap_json = glob_reexport_crate_json("clap", "clap_builder");
    let clap_idx = index_line(
        "clap",
        "4.6.10",
        false,
        r#"{"name":"clap_builder","req":"=4.6.10","kind":"normal"}"#,
        None,
    );
    let builder_idx = index_line("clap_builder", "4.6.10", false, "", None);
    let builder_json = struct_crate_json("clap_builder", "Command", "CLI builder.", None);

    let online = Arc::new(AtomicBool::new(false));
    let online_c = Arc::clone(&online);
    let reqs = Arc::new(Mutex::new(Vec::new()));
    let reqs_c = Arc::clone(&reqs);

    let http = MockHttp::start(move |path| {
        reqs_c.lock().unwrap().push(path.to_owned());
        if !online_c.load(Ordering::SeqCst) {
            return response("503 Service Unavailable", b"");
        }
        if path == index_route("clap") {
            response("200 OK", clap_idx.as_bytes())
        } else if path == index_route("clap_builder") {
            response("200 OK", builder_idx.as_bytes())
        } else if path == docs_route("clap_builder", "4.6.10") {
            response("200 OK", builder_json.as_bytes())
        } else {
            response("404 Not Found", b"")
        }
    });

    // Warm `clap` docs.json (no deps.json) while network returns 503.
    let dir = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name: CrateName = "clap".parse().unwrap();
    let ver = CrateVersion::new("4.6.10".parse().unwrap());
    write_atomic(&cache.crate_json_path(&name, &ver), clap_json.as_bytes()).unwrap();

    let endpoints = Endpoints {
        index: http.url(),
        docs: http.url(),
        archive: http.url(),
    };
    let client = DocsRsClient::with_endpoints(endpoints)
        .unwrap()
        .with_failure_ttl(Duration::from_millis(60));
    let server = McpServer::new(cache, client);

    let mut params = get_item_params("clap", "clap::Command");
    params.version = Some("4.6.10".to_owned());

    // 1. Offline: fails index once, remembers Unavailable within TTL.
    let err = server
        .lookup_item(params.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("`clap_builder::*`"), "got:\n{err}");
    let after_first = reqs.lock().unwrap().len();
    assert_eq!(after_first, 1);

    // 2. Immediate retry within TTL: 0 requests.
    assert!(server.lookup_item(params.clone()).await.is_err());
    assert_eq!(reqs.lock().unwrap().len(), after_first);

    // 3. Network recovers + TTL expires: SAME server process resolves `clap::Command`!
    online.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let md = server.lookup_item(params).await.unwrap();
    assert!(
        md.starts_with("# clap::Command\n\n*struct re-exported from clap_builder 4.6.10*"),
        "got:\n{md}"
    );
}

#[tokio::test]
async fn reexport_facade_rewrites_and_merges_suggestions_from_hops() {
    let facade_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "facade", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2, 3] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_builder", "name": "dep_builder", "id": 90, "is_glob": true } } },
            "2": { "id": 2, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_derive", "name": "dep_derive", "id": 91, "is_glob": true } } },
            "3": { "id": 3, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_util::stream", "name": "stream", "id": 92, "is_glob": false } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["facade"], "kind": "module" },
            "90": { "crate_id": 1, "path": ["dep_builder"], "kind": "module" },
            "91": { "crate_id": 2, "path": ["dep_derive"], "kind": "module" },
            "92": { "crate_id": 3, "path": ["dep_util", "stream"], "kind": "module" }
        }
    }"#;
    let dep_builder_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "dep_builder", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1, 2, 3, 4] } } },
            "1": { "id": 1, "crate_id": 0, "name": "Command", "visibility": "public", "inner": { "struct": { "kind": { "unit": null }, "generics": {}, "impls": [10] } } },
            "2": { "id": 2, "crate_id": 0, "name": "command", "visibility": "public", "inner": { "macro": "macro_rules! command {}" } },
            "3": { "id": 3, "crate_id": 0, "name": "Parser", "visibility": "public", "inner": { "trait": { "items": [] } } },
            "4": { "id": 4, "crate_id": 0, "name": "builder", "visibility": "public", "inner": { "module": { "items": [5] } } },
            "5": { "id": 5, "crate_id": 0, "name": "Arg", "visibility": "public", "inner": { "struct": { "kind": { "unit": null }, "generics": {}, "impls": [] } } },
            "10": { "id": 10, "crate_id": 0, "name": null, "inner": { "impl": { "items": [11] } } },
            "11": { "id": 11, "crate_id": 0, "name": "new", "visibility": "public", "inner": { "function": {} } }
        },
        "paths": {}
    }"#;
    let dep_derive_json = struct_crate_json("dep_derive", "Parser", "Derive Parser.", None);
    let dep_util_json = r#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "dep_util", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1] } } },
            "1": { "id": 1, "crate_id": 0, "name": "stream", "visibility": "public", "inner": { "module": { "items": [2] } } },
            "2": { "id": 2, "crate_id": 0, "name": "StreamExt", "visibility": "public", "inner": { "trait": { "items": [] } } }
        },
        "paths": {}
    }"#;

    let facade_deps = r#"
        {"name":"dep_builder","req":"^1.0","kind":"normal"},
        {"name":"dep_derive","req":"^1.0","kind":"normal"},
        {"name":"dep_util","req":"^1.0","kind":"normal"}
    "#;
    let routes = HashMap::from([
        (
            index_route("facade"),
            response(
                "200 OK",
                index_line("facade", "1.0.0", false, facade_deps, None).as_bytes(),
            ),
        ),
        (
            docs_route("facade", "1.0.0"),
            response("200 OK", facade_json.as_bytes()),
        ),
        (
            index_route("dep_builder"),
            response(
                "200 OK",
                index_line("dep_builder", "1.0.0", false, "", None).as_bytes(),
            ),
        ),
        (
            docs_route("dep_builder", "1.0.0"),
            response("200 OK", dep_builder_json.as_bytes()),
        ),
        (
            index_route("dep_derive"),
            response(
                "200 OK",
                index_line("dep_derive", "1.0.0", false, "", None).as_bytes(),
            ),
        ),
        (
            docs_route("dep_derive", "1.0.0"),
            response("200 OK", dep_derive_json.as_bytes()),
        ),
        (
            index_route("dep_util"),
            response(
                "200 OK",
                index_line("dep_util", "1.0.0", false, "", None).as_bytes(),
            ),
        ),
        (
            docs_route("dep_util", "1.0.0"),
            response("200 OK", dep_util_json.as_bytes()),
        ),
    ]);
    let registry = MockRegistry::start(routes);
    let (_dir, server) = registry.server();
    let miss = |path: &str| {
        let p = get_item_params("facade", path);
        async { server.lookup_item(p).await.unwrap_err().to_string() }
    };

    // Glob hop rewrites target suggestions back to facade namespace and preserves re-export hint.
    let cmd = miss("facade::Comand").await;
    assert!(
        cmd.contains(
            ". Did you mean `facade::Command`, `facade::command`? This path re-exports `dep_builder::*`"
        ),
        "got: {cmd}"
    );
    assert!(!cmd.contains("`dep_builder::Command`"), "got: {cmd}");

    // Multi-glob crates both exporting `Parser` deduplicate to one `facade::Parser`.
    let parser = miss("facade::Parsr").await;
    assert!(
        parser.contains(". Did you mean `facade::Parser`? This path re-exports"),
        "got: {parser}"
    );
    assert_eq!(
        parser.matches("`facade::Parser`").count(),
        1,
        "got: {parser}"
    );

    // Associated-item and middle-segment typos work across re-export hops.
    let assoc = miss("facade::Command::ne").await;
    assert!(
        assoc.contains(". Did you mean `facade::Command::new`?"),
        "got: {assoc}"
    );
    let mid = miss("facade::buider::Arg").await;
    assert!(
        mid.contains(". Did you mean `facade::builder::Arg`?"),
        "got: {mid}"
    );

    // Named module re-export rewrites target suggestions into `facade::stream::*`.
    let named = miss("facade::stream::StreamEx").await;
    assert!(
        named.contains(
            ". Did you mean `facade::stream::StreamExt`? This path re-exports `dep_util::stream::*`"
        ),
        "got: {named}"
    );

    // Middle-segment typo through a named external module re-export recovers the facade path.
    let named_mid = miss("facade::strem::StreamExt").await;
    assert!(
        named_mid.contains(". Did you mean `facade::stream::StreamExt`?"),
        "got: {named_mid}"
    );

    // Unrelated miss stays suggestion-free.
    let far = miss("facade::completely_unrelated").await;
    assert!(!far.contains("Did you mean"), "got: {far}");
}
