//! Offline tests for `search_items`, warm search latency, batch/ID `get_item`,
//! and safe cached/registry source reading.

mod common;

use common::crate_archive::{crate_archive, sha256_hex};
use common::fixtures::{SEMVER_V61, get_item_params};
use common::mock_http::{MockHttp, response};
use rmcp::handler::server::wrapper::Parameters;
use rust_docs_mcp::cache::{CacheSlot, DEFAULT_LRU_CAPACITY, DocsCache, write_atomic};
use rust_docs_mcp::cache_tools::SourceParam;
use rust_docs_mcp::docs_rs::{DocsRsClient, Endpoints, SourceError};
use rust_docs_mcp::domain::{CrateName, CrateVersion, VersionSpec};
use rust_docs_mcp::mcp::{MAX_BATCH_ITEMS, McpServer, ToolError};
use rust_docs_mcp::overview::{CrateOverviewParams, OverviewSection};
use rust_docs_mcp::query::{IncludeSection, ItemSelector, resolve_selector_all};
use rust_docs_mcp::rustdoc::{self, Span};
use rust_docs_mcp::search::{
    DEFAULT_SEARCH_LIMIT, ItemKindFilter, SearchError, SearchIndex, SearchItemsParams, SearchMode,
    SearchQuery, format_results,
};
use rust_docs_mcp::source::{self, SourceReadError};
use rust_docs_mcp::sources;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;

fn semver_crate() -> (Arc<rustdoc::Crate>, CrateName, CrateVersion) {
    let krate = Arc::new(rustdoc::parse_bytes(SEMVER_V61).unwrap());
    let name: CrateName = "semver".parse().unwrap();
    let version = CrateVersion::new("1.0.28".parse().unwrap());
    (krate, name, version)
}

#[test]
fn search_fuzzy_exact_browse_filters_and_errors() {
    let (krate, name, version) = semver_crate();
    let index = SearchIndex::build(&krate, &name);

    // Fuzzy typo finds `semver::Version` and ranks it first.
    let fuzzy = index
        .search(&SearchQuery {
            query: Some("Verson"),
            mode: SearchMode::Fuzzy,
            kind: None,
            path_filter: None,
            limit: DEFAULT_SEARCH_LIMIT,
        })
        .unwrap();
    assert!(!fuzzy.hits.is_empty());
    assert_eq!(fuzzy.hits[0].path, "semver::Version");
    assert_eq!(fuzzy.hits[0].kind, "struct");
    assert!(!fuzzy.hits[0].summary.is_empty());

    // Exact mode rejects typo, accepts exact token.
    let exact_miss = index
        .search(&SearchQuery {
            query: Some("Verson"),
            mode: SearchMode::Exact,
            kind: None,
            path_filter: None,
            limit: DEFAULT_SEARCH_LIMIT,
        })
        .unwrap();
    assert!(exact_miss.hits.is_empty());

    // Re-export from private module (`pub use crate::parse::Error`) is searchable at public path.
    let err_hits = index
        .search(&SearchQuery {
            query: Some("Error"),
            mode: SearchMode::Exact,
            kind: Some(ItemKindFilter::Struct),
            path_filter: None,
            limit: 5,
        })
        .unwrap();
    assert_eq!(err_hits.hits[0].path, "semver::Error");

    // Browse mode (`query: None`) with kind + path filters.
    let variants = index
        .search(&SearchQuery {
            query: None,
            mode: SearchMode::Fuzzy,
            kind: Some(ItemKindFilter::Variant),
            path_filter: Some("semver::Op"),
            limit: 3,
        })
        .unwrap();
    assert_eq!(variants.hits.len(), 3);
    assert!(variants.total >= 8);
    assert!(
        variants
            .hits
            .iter()
            .all(|h| h.path.starts_with("semver::Op::"))
    );

    // One-line row formatting includes path, kind, ID, and summary.
    let formatted = format_results(&name, &version, Some("Verson"), &fuzzy);
    for row in formatted.lines().filter(|l| l.starts_with("- ")) {
        assert!(!row.contains('\n'));
    }
    assert!(formatted.contains("`semver::Version` (struct, #75) — "));

    // Validation errors on zero limit and invalid kind, plus query token cap.
    assert!(matches!(
        index.search(&SearchQuery {
            query: None,
            mode: SearchMode::Fuzzy,
            kind: None,
            path_filter: None,
            limit: 0,
        }),
        Err(SearchError::InvalidLimit)
    ));
    assert!(serde_json::from_str::<ItemKindFilter>("\"not_a_kind\"").is_err());
    assert_eq!(
        serde_json::from_str::<ItemKindFilter>("\"re-export\"").unwrap(),
        ItemKindFilter::ReExport
    );
    assert_eq!(
        serde_json::from_str::<ItemKindFilter>("\"method\"").unwrap(),
        ItemKindFilter::Fn
    );

    let filler: String = (1..=20)
        .map(|i| format!("zzq{i:02}"))
        .collect::<Vec<_>>()
        .join(" ");
    let dropped_past_cap = index
        .search(&SearchQuery {
            query: Some(&format!("{filler} Version")),
            mode: SearchMode::Exact,
            kind: None,
            path_filter: None,
            limit: 5,
        })
        .unwrap();
    assert!(
        dropped_past_cap.hits.is_empty(),
        "tokens beyond MAX_QUERY_TOKENS should be ignored"
    );
    let kept_within_cap = index
        .search(&SearchQuery {
            query: Some(&format!("Version {filler}")),
            mode: SearchMode::Fuzzy,
            kind: None,
            path_filter: None,
            limit: 5,
        })
        .unwrap();
    assert!(
        kept_within_cap
            .hits
            .iter()
            .any(|h| h.path == "semver::Version")
    );
}

#[test]
fn search_indexes_external_reexports_and_globs() {
    let json = br#"{
        "root": 0,
        "format_version": 61,
        "index": {
            "0": { "id": 0, "name": "facade", "inner": { "module": { "items": [1, 2, 3] } } },
            "1": { "id": 1, "inner": { "use": { "source": "ext_core::Serialize", "name": "Serialize", "id": 999, "is_glob": false } } },
            "2": { "id": 2, "name": "inner", "inner": { "module": { "items": [4] } } },
            "3": { "id": 3, "inner": { "use": { "source": "inner", "name": "inner", "id": 2, "is_glob": true } } },
            "4": { "id": 4, "name": "GlobItem", "docs": "Exported via glob.", "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [] } } }
        },
        "paths": {}
    }"#;
    let krate = rustdoc::parse_bytes(json).unwrap();
    let name: CrateName = "facade".parse().unwrap();
    let index = SearchIndex::build(&krate, &name);

    let reexport = index
        .search(&SearchQuery {
            query: Some("Serialize"),
            mode: SearchMode::Exact,
            kind: Some(ItemKindFilter::ReExport),
            path_filter: None,
            limit: 5,
        })
        .unwrap();
    assert_eq!(reexport.hits.len(), 1);
    assert_eq!(reexport.hits[0].path, "facade::Serialize");
    assert!(reexport.hits[0].summary.contains("ext_core::Serialize"));

    let globbed = index
        .search(&SearchQuery {
            query: Some("GlobItem"),
            mode: SearchMode::Exact,
            kind: Some(ItemKindFilter::Struct),
            path_filter: None,
            limit: 5,
        })
        .unwrap();
    assert!(globbed.hits.iter().any(|h| h.path == "facade::GlobItem"));
}

#[test]
fn search_keeps_distinct_items_sharing_a_path() {
    let json = br#"{
        "root": 0,
        "format_version": 61,
        "index": {
            "0": { "id": 0, "name": "tracing_demo", "inner": { "module": { "items": [1, 2, 3, 4] } } },
            "1": { "id": 1, "name": "span", "docs": "Span module.", "inner": { "module": { "items": [] } } },
            "2": { "id": 2, "name": "span", "docs": "Constructs a new span.", "inner": { "macro": "macro_rules! span { () => {} }" } },
            "3": { "id": 3, "name": "event", "docs": "Event module.", "inner": { "module": { "items": [] } } },
            "4": { "id": 4, "name": "event", "docs": "Constructs a new event.", "inner": { "macro": "macro_rules! event { () => {} }" } }
        },
        "paths": {}
    }"#;
    let krate = rustdoc::parse_bytes(json).unwrap();
    let name: CrateName = "tracing-demo".parse().unwrap();
    let index = SearchIndex::build(&krate, &name);

    let span_hits = index
        .search(&SearchQuery {
            query: Some("span"),
            mode: SearchMode::Exact,
            kind: None,
            path_filter: None,
            limit: 10,
        })
        .unwrap();
    assert!(
        span_hits
            .hits
            .iter()
            .any(|h| h.path == "tracing_demo::span" && h.kind == "module")
    );
    assert!(
        span_hits
            .hits
            .iter()
            .any(|h| h.path == "tracing_demo::span" && h.kind == "macro")
    );

    let event_macros = index
        .search(&SearchQuery {
            query: Some("event"),
            mode: SearchMode::Exact,
            kind: Some(ItemKindFilter::Macro),
            path_filter: None,
            limit: 10,
        })
        .unwrap();
    assert_eq!(event_macros.hits.len(), 1);
    assert_eq!(event_macros.hits[0].path, "tracing_demo::event");
    assert_eq!(event_macros.hits[0].kind, "macro");
}

#[test]
fn lookup_by_id_and_struct_field_resolves_canonical_paths() {
    let (krate, name, version) = semver_crate();

    // Inherent method ID (`151` = `VersionReq::parse`) not present in `krate.paths`.
    let method_sel: ItemSelector = "#151".parse().unwrap();
    let resolved_method = resolve_selector_all(&krate, &name, &version, &method_sel, None).unwrap();
    assert_eq!(resolved_method[0].path, "semver::VersionReq::parse");

    // Struct field path lookup (`semver::Version::major`).
    let field_sel: ItemSelector = "semver::Version::major".parse().unwrap();
    let resolved_field = resolve_selector_all(&krate, &name, &version, &field_sel, None).unwrap();
    assert_eq!(resolved_field[0].item.name.as_deref(), Some("major"));
    assert_eq!(resolved_field[0].item.kind_tag(), "field");
}

#[test]
fn id_lookup_reuses_public_reexport_path_and_deterministic_owner_fallback() {
    // Re-export from a private module: `krate.paths` has the private path,
    // while `SearchIndex` discovers the public re-export path.
    let json = br#"{
        "root": 0,
        "format_version": 61,
        "index": {
            "0": { "id": 0, "name": "tok", "inner": { "module": { "items": [1] } } },
            "1": { "id": 1, "name": "fs", "inner": { "module": { "items": [2] } } },
            "2": { "id": 2, "inner": { "use": { "source": "dir_builder::DirBuilder", "name": "DirBuilder", "id": 130, "is_glob": false } } },
            "130": { "id": 130, "name": "DirBuilder", "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [] } } }
        },
        "paths": {
            "130": { "crate_id": 0, "path": ["tok", "fs", "dir_builder", "DirBuilder"], "kind": "struct" }
        }
    }"#;
    let krate = rustdoc::parse_bytes(json).unwrap();
    let name: CrateName = "tok".parse().unwrap();
    let version = CrateVersion::new("1.0.0".parse().unwrap());
    let index = SearchIndex::build(&krate, &name);

    let hits = index
        .search(&SearchQuery {
            query: Some("DirBuilder"),
            mode: SearchMode::Exact,
            kind: Some(ItemKindFilter::Struct),
            path_filter: None,
            limit: 5,
        })
        .unwrap();
    assert_eq!(hits.hits[0].path, "tok::fs::DirBuilder");

    let resolved = resolve_selector_all(
        &krate,
        &name,
        &version,
        &"#130".parse().unwrap(),
        Some(index.id_paths()),
    )
    .unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].path, "tok::fs::DirBuilder");

    // Deterministic owner fallback for blanket/trait impl items shared across owners (`#25` in semver).
    let (semver_krate, semver_name, semver_ver) = semver_crate();
    let id_sel: ItemSelector = "#25".parse().unwrap();
    let first_path = resolve_selector_all(&semver_krate, &semver_name, &semver_ver, &id_sel, None)
        .unwrap()
        .remove(0)
        .path;
    for _ in 0..8 {
        let reparsed = rustdoc::parse_bytes(SEMVER_V61).unwrap();
        let next_path = resolve_selector_all(&reparsed, &semver_name, &semver_ver, &id_sel, None)
            .unwrap()
            .remove(0)
            .path;
        assert_eq!(next_path, first_path);
    }
    assert_eq!(first_path, "semver::BuildMetadata::borrow");
}

#[test]
fn path_lookup_returns_both_method_and_field_on_name_collision() {
    let json = br#"{
        "root": 0,
        "format_version": 61,
        "index": {
            "0": { "id": 0, "name": "demo", "inner": { "module": { "items": [1] } } },
            "1": {
                "id": 1,
                "name": "Widget",
                "inner": {
                    "struct": {
                        "kind": { "plain": { "fields": [2], "has_stripped_fields": false } },
                        "generics": {},
                        "impls": [3]
                    }
                }
            },
            "2": { "id": 2, "name": "value", "docs": "Public field.", "inner": { "struct_field": { "primitive": "u32" } } },
            "3": {
                "id": 3,
                "inner": {
                    "impl": {
                        "generics": {},
                        "for": { "resolved_path": { "path": "Widget", "id": 1 } },
                        "items": [4]
                    }
                }
            },
            "4": {
                "id": 4,
                "name": "value",
                "docs": "Inherent getter method.",
                "inner": {
                    "function": {
                        "sig": { "inputs": [], "output": { "primitive": "u32" } },
                        "generics": {},
                        "header": {}
                    }
                }
            }
        },
        "paths": {
            "1": { "crate_id": 0, "path": ["demo", "Widget"], "kind": "struct" }
        }
    }"#;
    let krate = rustdoc::parse_bytes(json).unwrap();
    let name: CrateName = "demo".parse().unwrap();
    let version = CrateVersion::new("0.1.0".parse().unwrap());
    let sel: ItemSelector = "demo::Widget::value".parse().unwrap();

    let all = resolve_selector_all(&krate, &name, &version, &sel, None).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].item.kind_tag(), "fn");
    assert_eq!(all[1].item.kind_tag(), "field");
}

#[tokio::test]
async fn get_item_returns_every_item_sharing_a_path_and_keeps_id_and_single_unchanged() {
    // Fixture covering same-path items across Rust namespaces, globs, and re-export hints:
    // - `collide::dual`: module + fn + declarative macro + attribute proc macro (out of ID order)
    // - `collide::attr`: external `use` listed BEFORE `mod attr` (`Helper` omitted from `paths`)
    // - `collide::globbed`: direct module + glob-re-exported function (with glob cycle to root)
    // - `collide::Dup`: same external `use` target (#999) directly and via glob (keeps outer `use`)
    // - `collide::Widget`: `fn` (#12) has LOWER ID than `struct` (#13), plus method `Widget::run`
    // - `collide::OnlyOne`: single item (whole-text equality check)
    // - `collide::hidden_dual`: paths-only collision (#17, #18, #19 absent from `root.items`)
    // - `collide::event` / `collide::only_fn` / `collide::dual_use`: `Reexports::nearest` hints
    // - `collide::v1`: self-aliased root module (`pub use crate as v1`)
    // - `collide::sub`: lower-ID `fn sub` (#27) + `mod sub` (#28) for `crate_overview(focus=...)`
    let json = br#"{
        "root": 0,
        "format_version": 61,
        "index": {
            "0": { "id": 0, "name": "collide", "visibility": "public",
                   "inner": { "module": { "items": [
                       4, 2, 3, 1, 7, 5, 10, 8, 12, 13, 15, 20, 21, 22, 23, 24, 25, 26, 27, 28, 30, 31
                   ] } } },
            "1": { "id": 1, "name": "dual", "visibility": "public", "docs": "Dual module.",
                   "inner": { "module": { "items": [] } } },
            "2": { "id": 2, "name": "dual", "visibility": "public", "docs": "Dual function.",
                   "inner": { "function": { "sig": { "inputs": [], "output": null }, "generics": {}, "header": {} } } },
            "3": { "id": 3, "name": "dual", "visibility": "public", "docs": "Dual declarative macro.",
                   "inner": { "macro": "macro_rules! dual { () => {} }" } },
            "4": { "id": 4, "name": "dual", "visibility": "public", "docs": "Dual attribute macro.",
                   "inner": { "proc_macro": { "kind": "attr", "helpers": [] } } },
            "5": { "id": 5, "name": "attr", "visibility": "public", "docs": "Attr module.",
                   "inner": { "module": { "items": [6] } } },
            "6": { "id": 6, "name": "Helper", "visibility": "public", "docs": "Inside attr module.",
                   "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [] } } },
            "7": { "id": 7, "name": null, "visibility": "public",
                   "inner": { "use": { "source": "collide_macros::attr", "name": "attr", "id": 99, "is_glob": false } } },
            "8": { "id": 8, "name": "globbed", "visibility": "public", "docs": "Globbed module.",
                   "inner": { "module": { "items": [] } } },
            "9": { "id": 9, "name": "globbed", "visibility": "public", "docs": "Globbed function.",
                   "inner": { "function": { "sig": { "inputs": [], "output": null }, "generics": {}, "header": {} } } },
            "10": { "id": 10, "name": null, "visibility": "public",
                    "inner": { "use": { "source": "inner", "name": "inner", "id": 11, "is_glob": true } } },
            "11": { "id": 11, "name": "inner", "visibility": "default",
                    "inner": { "module": { "items": [9, 32, 33] } } },
            "12": { "id": 12, "name": "Widget", "visibility": "public", "docs": "Widget constructor fn.",
                    "inner": { "function": { "sig": { "inputs": [], "output": null }, "generics": {}, "header": {} } } },
            "13": { "id": 13, "name": "Widget", "visibility": "public", "docs": "Widget struct.",
                    "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [14] } } },
            "14": { "id": 14, "inner": { "impl": { "generics": {}, "for": { "resolved_path": { "path": "Widget", "id": 13 } }, "items": [16] } } },
            "15": { "id": 15, "name": "OnlyOne", "visibility": "public", "docs": "Single item.",
                    "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [] } } },
            "16": { "id": 16, "name": "run", "visibility": "public", "docs": "Runs the widget.",
                    "inner": { "function": { "sig": { "inputs": [], "output": null }, "generics": {}, "header": {} } } },
            "17": { "id": 17, "name": "hidden_dual", "visibility": "public", "docs": "Hidden fn.",
                    "inner": { "function": { "sig": { "inputs": [], "output": null }, "generics": {}, "header": {} } } },
            "18": { "id": 18, "name": "hidden_dual", "visibility": "public", "docs": "Hidden macro.",
                    "inner": { "macro": "macro_rules! hidden_dual { () => {} }" } },
            "19": { "id": 19, "name": "hidden_dual", "visibility": "public", "docs": "Hidden module.",
                    "inner": { "module": { "items": [] } } },
            "20": { "id": 20, "name": null, "visibility": "public",
                    "inner": { "use": { "source": "ext::Dup", "name": "Dup", "id": 999, "is_glob": false } } },
            "21": { "id": 21, "name": "event", "visibility": "public",
                    "inner": { "macro": "macro_rules! event { () => {} }" } },
            "22": { "id": 22, "name": null, "visibility": "public",
                    "inner": { "use": { "source": "ext_core::event", "name": "event", "id": 901, "is_glob": false } } },
            "23": { "id": 23, "name": "only_fn", "visibility": "public",
                    "inner": { "function": { "sig": { "inputs": [], "output": null }, "generics": {}, "header": {} } } },
            "24": { "id": 24, "name": null, "visibility": "public",
                    "inner": { "use": { "source": "ext_a::dual_use", "name": "dual_use", "id": 902, "is_glob": false } } },
            "25": { "id": 25, "name": null, "visibility": "public",
                    "inner": { "use": { "source": "ext_b::dual_use", "name": "dual_use", "id": 903, "is_glob": false } } },
            "26": { "id": 26, "name": null, "visibility": "public",
                    "inner": { "use": { "source": "crate", "name": "v1", "id": 0, "is_glob": false } } },
            "27": { "id": 27, "name": "sub", "visibility": "public", "docs": "Sub function.",
                    "inner": { "function": { "sig": { "inputs": [], "output": null }, "generics": {}, "header": {} } } },
            "28": { "id": 28, "name": "sub", "visibility": "public", "docs": "Sub module.",
                    "inner": { "module": { "items": [29] } } },
            "29": { "id": 29, "name": "Inside", "visibility": "public",
                    "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [] } } },
            "30": { "id": 30, "name": null, "visibility": "public",
                    "inner": { "use": { "source": "ext_glob", "name": "ext_glob", "id": 904, "is_glob": true } } },
            "31": { "id": 31, "name": "LocalTrait", "visibility": "public",
                    "inner": { "trait": { "items": [], "generics": {}, "bounds": [] } } },
            "32": { "id": 32, "name": null, "visibility": "public",
                    "inner": { "use": { "source": "prelude::Dup", "name": "Dup", "id": 999, "is_glob": false } } },
            "33": { "id": 33, "name": null, "visibility": "public",
                    "inner": { "use": { "source": "crate", "name": "collide", "id": 0, "is_glob": true } } }
        },
        "paths": {
            "1": { "crate_id": 0, "path": ["collide", "dual"], "kind": "module" },
            "2": { "crate_id": 0, "path": ["collide", "dual"], "kind": "function" },
            "3": { "crate_id": 0, "path": ["collide", "dual"], "kind": "macro" },
            "4": { "crate_id": 0, "path": ["collide", "dual"], "kind": "proc_attribute" },
            "5": { "crate_id": 0, "path": ["collide", "attr"], "kind": "module" },
            "8": { "crate_id": 0, "path": ["collide", "globbed"], "kind": "module" },
            "9": { "crate_id": 0, "path": ["collide", "inner", "globbed"], "kind": "function" },
            "12": { "crate_id": 0, "path": ["collide", "Widget"], "kind": "function" },
            "13": { "crate_id": 0, "path": ["collide", "Widget"], "kind": "struct" },
            "15": { "crate_id": 0, "path": ["collide", "OnlyOne"], "kind": "struct" },
            "17": { "crate_id": 0, "path": ["collide", "hidden_dual"], "kind": "function" },
            "18": { "crate_id": 0, "path": ["collide", "hidden_dual"], "kind": "macro" },
            "19": { "crate_id": 0, "path": ["collide", "hidden_dual"], "kind": "module" },
            "27": { "crate_id": 0, "path": ["collide", "sub"], "kind": "function" },
            "28": { "crate_id": 0, "path": ["collide", "sub"], "kind": "module" },
            "99": { "crate_id": 1, "path": ["collide_macros", "attr"], "kind": "proc_attribute" },
            "901": { "crate_id": 1, "path": ["ext_core", "event"], "kind": "module" },
            "902": { "crate_id": 1, "path": ["ext_a", "dual_use"], "kind": "trait" },
            "903": { "crate_id": 1, "path": ["ext_b", "dual_use"], "kind": "proc_derive" },
            "904": { "crate_id": 1, "path": ["ext_glob"], "kind": "module" },
            "999": { "crate_id": 1, "path": ["ext", "Dup"], "kind": "struct" }
        }
    }"#;

    let cache_dir = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name: CrateName = "collide".parse().unwrap();
    let version = CrateVersion::new("0.1.0".parse().unwrap());
    let json_path = cache.crate_json_path(&name, &version);
    write_atomic(&json_path, json).unwrap();

    let http = MockHttp::start(|_| response("404 Not Found", b""));
    let endpoints = Endpoints {
        index: http.url(),
        docs: http.url(),
        archive: http.url(),
    };
    let server = McpServer::new(cache, DocsRsClient::with_endpoints(endpoints).unwrap());
    let lookup = |path: &str| {
        let mut p = get_item_params("collide", path);
        p.version = Some("0.1.0".to_owned());
        server.lookup_item(p)
    };

    // 1. Module + fn + macro + attribute macro at one path all appear in one response.
    let dual = lookup("collide::dual").await.unwrap();
    assert!(dual.contains("pub mod dual"), "missing module:\n{dual}");
    assert!(dual.contains("pub fn dual()"), "missing fn:\n{dual}");
    assert!(dual.contains("macro_rules! dual"), "missing macro:\n{dual}");
    assert!(dual.contains("#[dual]"), "missing attr macro:\n{dual}");
    assert_eq!(dual.matches("\n\n---\n\n").count(), 3, "got:\n{dual}");

    // 2. Module + external re-export (`tracing::instrument` / `sqlx::query` shape).
    let attr = lookup("collide::attr").await.unwrap();
    assert!(attr.contains("pub mod attr"), "missing module:\n{attr}");
    assert!(
        attr.contains("pub use collide_macros::attr;"),
        "missing external re-export:\n{attr}"
    );

    // Intermediate segment descends into `#5` past `#7` (`Helper` is absent from `paths`).
    let helper = lookup("collide::attr::Helper").await.unwrap();
    assert!(helper.contains("pub struct Helper;"), "got:\n{helper}");

    // Missing child of `collide::attr` stops in `mod attr`, not the external re-export.
    let missing_err = lookup("collide::attr::Missing")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        !missing_err.contains("collide_macros"),
        "unexpected re-export hint:\n{missing_err}"
    );

    // 3. Direct module + glob-re-exported function both resolve (and glob cycle terminates).
    let globbed = lookup("collide::globbed").await.unwrap();
    assert!(globbed.contains("pub mod globbed"), "got:\n{globbed}");
    assert!(globbed.contains("pub fn globbed()"), "got:\n{globbed}");

    // External `use` re-exported both directly and via glob deduplicates by target ID,
    // keeping the outer module's `pub use ext::Dup;`.
    let dup = lookup("collide::Dup").await.unwrap();
    assert_eq!(
        dup,
        "# collide::Dup\n\n*re-export in collide 0.1.0*\n\n```rust\npub use ext::Dup;\n```"
    );

    // 4. Lower-ID `fn Widget` (#12) + `struct Widget` (#13): both resolve, and
    // `Widget::run` iterates past `#12` to find the method on `#13`.
    let widget = lookup("collide::Widget").await.unwrap();
    assert!(widget.contains("pub struct Widget;"), "got:\n{widget}");
    assert!(widget.contains("pub fn Widget()"), "got:\n{widget}");
    let run = lookup("collide::Widget::run").await.unwrap();
    assert!(run.contains("pub fn run()"), "got:\n{run}");

    // 5. Common single-item case stays byte-for-byte unchanged.
    let single = lookup("collide::OnlyOne").await.unwrap();
    assert_eq!(
        single,
        "# collide::OnlyOne\n\n*struct in collide 0.1.0*\n\n```rust\npub struct OnlyOne;\n```\n\n## Docs\n\nSingle item."
    );

    // 6. Lookup by numeric ID returns only that single item, unchanged.
    let by_id = lookup("#4").await.unwrap();
    assert_eq!(
        by_id,
        "# collide::dual\n\n*proc macro in collide 0.1.0*\n\n```rust\n#[dual]\n```\n\n## Docs\n\nDual attribute macro."
    );

    // 7. Self-aliased module (`pub use crate as v1`) resolves nested items cleanly.
    let aliased = lookup("collide::v1::OnlyOne").await.unwrap();
    assert!(aliased.contains("pub struct OnlyOne;"), "got:\n{aliased}");

    // 8. Missing-path re-export hints skip local fn/macro items, list every unresolved `use`,
    // and stop without a hint on local types.
    let event_err = lookup("collide::event::Event")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        event_err.contains("`ext_core::event::*`"),
        "expected external re-export hint past macro:\n{event_err}"
    );
    let fn_err = lookup("collide::only_fn::Missing")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        fn_err.contains("`ext_glob::*`"),
        "expected glob hint past local fn:\n{fn_err}"
    );
    let dual_use_err = lookup("collide::dual_use::Missing")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        dual_use_err.contains("`ext_a::dual_use::*`")
            && dual_use_err.contains("`ext_b::dual_use::*`"),
        "expected every unresolved use source:\n{dual_use_err}"
    );
    let trait_err = lookup("collide::LocalTrait::missing")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        !trait_err.contains("ext_glob"),
        "local trait should not emit glob hint:\n{trait_err}"
    );

    // 9. Determinism across out-of-order `root.items` AND `krate.paths`-only `HashMap` scans.
    for (path, expected_ids) in [
        ("collide::dual", vec![1u32, 2, 3, 4]),
        ("collide::hidden_dual", vec![17u32, 18, 19]),
    ] {
        for _ in 0..8 {
            let krate = rustdoc::parse_bytes(json).unwrap();
            let sel: ItemSelector = path.parse().unwrap();
            let ids: Vec<u32> = resolve_selector_all(&krate, &name, &version, &sel, None)
                .unwrap()
                .into_iter()
                .map(|r| r.item.id.as_u32())
                .collect();
            assert_eq!(ids, expected_ids, "non-deterministic order for `{path}`");
        }
    }

    // 10. `crate_overview(focus=...)` on a path with a lower-ID fn (#27) and a module (#28)
    // focuses the module and renders its child tree.
    let overview = server
        .crate_overview(Parameters(CrateOverviewParams {
            crate_name: "collide".to_owned(),
            version: Some("0.1.0".to_owned()),
            sections: Some(vec![OverviewSection::Structure]),
            max_depth: None,
            focus: Some("collide::sub".to_owned()),
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        }))
        .await
        .unwrap();
    let structure = overview.data.structure.as_deref().unwrap();
    assert!(
        structure.contains("pub mod collide::sub") && structure.contains("pub struct Inside"),
        "expected crate_overview to focus module `collide::sub`, got:\n{structure}"
    );
}

#[test]
fn source_lookup_reads_cached_and_registry_and_rejects_escapes() {
    let dir = TempDir::new().unwrap();
    let name: CrateName = "semver".parse().unwrap();
    let version = CrateVersion::new("1.0.28".parse().unwrap());

    // Build a fake Cargo registry checkout and verify in-place lookup.
    let cargo_home = dir.path().join("cargo");
    let reg_crate = cargo_home
        .join("registry")
        .join("src")
        .join("index.crates.io-abc123")
        .join("semver-1.0.28");
    fs::create_dir_all(reg_crate.join("src")).unwrap();
    fs::write(reg_crate.join("Cargo.toml"), "[package]\nname=\"semver\"\n").unwrap();
    fs::write(
        reg_crate.join("src/lib.rs"),
        "line1\nline2\nline3\npub struct Version {\n    pub major: u64,\n}\nline7\nline8\n",
    )
    .unwrap();

    assert_eq!(
        sources::find_cargo_registry_source_in(&cargo_home, &name, &version).as_deref(),
        Some(reg_crate.as_path())
    );

    // Candidate roots put the cached slot `source/` directory first.
    let roots = source::candidate_source_roots(dir.path(), &name, &version);
    assert_eq!(roots[0], dir.path().join("crates/semver/1.0.28/source"));

    // A missing cached root falls back to the registry; a cached copy takes precedence.
    let cached_src = dir.path().join("cached_source");
    fs::create_dir_all(cached_src.join("src")).unwrap();
    fs::write(cached_src.join("src/lib.rs"), "cached\n").unwrap();
    let read_lib = |roots: &[PathBuf]| {
        source::read_source_file(roots, Path::new("src/lib.rs"), &name, &version).unwrap()
    };
    assert!(
        read_lib(&[dir.path().join("no_cached_source"), reg_crate.clone()]).starts_with("line1")
    );
    assert_eq!(read_lib(&[cached_src, reg_crate.clone()]), "cached\n");

    // Valid span read with 1 context line.
    let span: Span =
        serde_json::from_str(r#"{"filename":"src/lib.rs","begin":[4,1],"end":[6,2]}"#).unwrap();
    let md = source::SourceReader::new(vec![reg_crate.clone()], name.clone(), version.clone())
        .read_span(Some(&span), 1)
        .unwrap();
    assert!(md.contains("## Source (`src/lib.rs:4-6`)"), "got:\n{md}");
    assert!(md.contains("3 | line3"), "got:\n{md}");
    assert!(md.contains("4 | pub struct Version {"), "got:\n{md}");
    assert!(md.contains("7 | line7"), "got:\n{md}");
    assert!(!md.contains("2 | line2"), "got:\n{md}");

    // Oversized files (> 4 MiB unified cap) are rejected cleanly.
    let huge = reg_crate.join("src/huge.rs");
    fs::write(
        &huge,
        vec![b'a'; (source::MAX_SOURCE_FILE_BYTES as usize) + 1],
    )
    .unwrap();
    let huge_span: Span =
        serde_json::from_str(r#"{"filename":"src/huge.rs","begin":[1,1],"end":[1,2]}"#).unwrap();
    assert!(matches!(
        source::SourceReader::new(vec![reg_crate.clone()], name.clone(), version.clone())
            .read_span(Some(&huge_span), 0),
        Err(SourceReadError::FileTooLarge {
            filename: _,
            limit_bytes: _
        })
    ));

    // Per-batch SourceReader reads a shared file from disk only once across multiple spans.
    let mut reader =
        source::SourceReader::new(vec![reg_crate.clone()], name.clone(), version.clone());
    let span2: Span =
        serde_json::from_str(r#"{"filename":"src/lib.rs","begin":[1,1],"end":[2,1]}"#).unwrap();
    assert!(reader.read_span(Some(&span), 1).is_ok());
    assert!(reader.read_span(Some(&span2), 0).is_ok());
    assert_eq!(reader.disk_reads(), 1);

    // Reject path traversal, absolute stdlib spans, empty paths, and symlink escapes.
    for bad in [
        "../Cargo.toml",
        "/etc/passwd",
        "/rustc/deadbeef/library/core/src/borrow.rs",
        "",
    ] {
        let bad_span: Span = serde_json::from_value(serde_json::json!({
            "filename": bad,
            "begin": [1, 1],
            "end": [1, 2]
        }))
        .unwrap();
        assert!(
            matches!(
                source::SourceReader::new(vec![reg_crate.clone()], name.clone(), version.clone())
                    .read_span(Some(&bad_span), 1),
                Err(SourceReadError::UnsafeSpanPath { filename: _ })
            ),
            "expected UnsafeSpanPath for `{bad}`"
        );
    }

    #[cfg(unix)]
    {
        let outside = dir.path().join("secret.rs");
        fs::write(&outside, "secret").unwrap();
        let link = reg_crate.join("src/escape.rs");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let link_span: Span =
            serde_json::from_str(r#"{"filename":"src/escape.rs","begin":[1,1],"end":[1,2]}"#)
                .unwrap();
        assert!(matches!(
            source::SourceReader::new(vec![reg_crate], name, version)
                .read_span(Some(&link_span), 0),
            Err(SourceReadError::UnsafeSpanPath { filename: _ })
        ));
    }
}

#[test]
fn source_reader_caches_failed_reads_as_unavailable() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/invalid_utf8.rs"), [0xff, 0xfe]).unwrap();
    let mut reader = source::SourceReader::new(
        vec![dir.path().to_path_buf()],
        "demo".parse().unwrap(),
        CrateVersion::new("0.1.0".parse().unwrap()),
    );
    for file in ["src/invalid_utf8.rs", "src/missing.rs"] {
        let span: Span = serde_json::from_value(serde_json::json!({
            "filename": file,
            "begin": [1, 1],
            "end": [1, 2]
        }))
        .unwrap();
        let first = reader.read_span(Some(&span), 0);
        assert!(
            matches!(first, Err(SourceReadError::Unavailable { reason: _ })),
            "{file}: {first:?}"
        );
        // The failure is cached for the batch, so a now-readable file is not re-read.
        fs::write(dir.path().join(file), "pub fn readable() {}\n").unwrap();
        let second = reader.read_span(Some(&span), 0);
        assert_eq!(format!("{second:?}"), format!("{first:?}"));
    }
    assert_eq!(reader.disk_reads(), 0);
}

#[tokio::test]
async fn get_item_source_inclusion_and_target_validation() {
    let cache_dir = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name: CrateName = "semver".parse().unwrap();
    let version = CrateVersion::new("1.0.28".parse().unwrap());
    let json_bytes = rustdoc::decode_bytes(SEMVER_V61).unwrap();
    let json_path = cache.crate_json_path(&name, &version);
    write_atomic(&json_path, &json_bytes).unwrap();

    // Seed a synthetic `source/src/lib.rs` long enough to cover `Version`'s span (lines 158..164).
    let src_file = json_path.with_file_name("source").join("src/lib.rs");
    fs::create_dir_all(src_file.parent().unwrap()).unwrap();
    let mut lines: Vec<String> = (1..=180).map(|n| format!("// line {n}")).collect();
    lines[157] = "pub struct Version {".to_owned();
    lines[163] = "}".to_owned();
    fs::write(&src_file, lines.join("\n")).unwrap();

    let http = MockHttp::start(|_| response("404 Not Found", b""));
    let endpoints = Endpoints {
        index: http.url(),
        docs: http.url(),
        archive: http.url(),
    };
    let server = McpServer::new(cache, DocsRsClient::with_endpoints(endpoints).unwrap());
    let mut p = get_item_params("semver", "75");
    p.version = Some("1.0.28".to_owned());
    p.include = Some(vec![IncludeSection::Signature, IncludeSection::Source]);
    p.context_lines = Some(2);
    let md = server.lookup_item(p).await.unwrap();
    assert!(md.contains("pub struct Version"), "got:\n{md}");
    assert!(
        md.contains("## Source (`src/lib.rs:158-164`)"),
        "got:\n{md}"
    );
    assert!(md.contains("156 | // line 156"), "got:\n{md}");
    assert!(md.contains("158 | pub struct Version {"), "got:\n{md}");
    assert!(md.contains("166 | // line 166"), "got:\n{md}");

    // Specifying both `path` and `items`, or neither, fails cleanly.
    let mut p = get_item_params("semver", "semver::Version");
    p.version = Some("1.0.28".to_owned());
    p.items = Some(vec!["semver::Op".to_owned()]);
    let both_err = server.lookup_item(p).await.unwrap_err();
    assert!(matches!(both_err, ToolError::Query(_)));

    let mut p = get_item_params("semver", "");
    p.version = Some("1.0.28".to_owned());
    p.path = None;
    p.items = Some(Vec::new());
    let empty_err = server.lookup_item(p).await.unwrap_err();
    assert!(matches!(empty_err, ToolError::Query(_)));

    // Malformed entry inside a batch fails only that entry instead of aborting the batch.
    let mut p = get_item_params("semver", "");
    p.version = Some("1.0.28".to_owned());
    p.path = None;
    p.items = Some(vec![
        "semver::Version".to_owned(),
        "a::::b".to_owned(),
        "semver::Op".to_owned(),
    ]);
    p.include = Some(vec![IncludeSection::Signature]);
    let partial = server.lookup_item(p).await.unwrap();
    assert!(partial.contains("pub struct Version"), "got:\n{partial}");
    assert!(partial.contains("# a::::b\n\n*Error:"), "got:\n{partial}");
    assert!(partial.contains("pub enum Op"), "got:\n{partial}");

    // Batch size cap rejects requests exceeding MAX_BATCH_ITEMS.
    let mut p = get_item_params("semver", "");
    p.version = Some("1.0.28".to_owned());
    p.path = None;
    p.items = Some(vec!["semver::Version".to_owned(); MAX_BATCH_ITEMS + 1]);
    p.include = Some(vec![IncludeSection::Signature]);
    let too_many = server.lookup_item(p).await.unwrap_err();
    assert!(matches!(too_many, ToolError::Query(_)));

    // context_lines is capped at MAX_CONTEXT_LINES even if caller requests 10_000.
    let mut p = get_item_params("semver", "75");
    p.version = Some("1.0.28".to_owned());
    p.include = Some(vec![IncludeSection::Source]);
    p.context_lines = Some(10_000);
    let capped_src = server.lookup_item(p).await.unwrap();
    // Span starts at line 158; MAX_CONTEXT_LINES=50 caps start at line 108, not line 1.
    assert!(
        capped_src.contains("108 | // line 108"),
        "got:\n{capped_src}"
    );
    assert!(
        !capped_src.contains("100 | // line 100"),
        "got:\n{capped_src}"
    );
}

#[tokio::test]
#[ignore = "requires network access to crates.io and docs.rs"]
async fn live_docs_rs_search_items_auto_caches_on_first_use() {
    let cache_dir = TempDir::new().unwrap();
    let server = McpServer::new(
        DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        DocsRsClient::new().unwrap(),
    );

    let out = server
        .search_items(Parameters(SearchItemsParams {
            crate_name: "itoa".to_owned(),
            version: None,
            query: Some("Buf".to_owned()),
            mode: None,
            kind: None,
            path: None,
            limit: Some(5),
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        }))
        .await
        .unwrap();
    assert!(out.text.contains("itoa::Buffer"), "got:\n{}", out.text);
    assert!(out.data.hits.iter().any(|h| h.path == "itoa::Buffer"));
}

#[tokio::test]
async fn get_item_include_source_uses_git_and_path_slot_roots() {
    let cache_dir = TempDir::new().unwrap();
    let local_dir = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let json_bytes = rustdoc::decode_bytes(SEMVER_V61).unwrap();

    let make_src = |marker: &str| {
        let mut lines: Vec<String> = (1..=180).map(|n| format!("// line {n}")).collect();
        lines[157] = format!("pub struct Version {{ /* {marker} */");
        lines[163] = "}".to_owned();
        lines.join("\n")
    };

    // Decoy registry copy with the same crate name + version must NOT be served for path/git.
    let name: CrateName = "semver".parse().unwrap();
    let version = CrateVersion::new("1.0.28".parse().unwrap());
    let reg_src = cache
        .crate_json_path(&name, &version)
        .with_file_name("source")
        .join("src/lib.rs");
    write_atomic(&reg_src, make_src("WRONG_REGISTRY_SOURCE").as_bytes()).unwrap();

    // 1. Seed Path slot pointing to `local_dir`.
    let canon_local = fs::canonicalize(local_dir.path()).unwrap();
    write_atomic(
        &canon_local.join("src/lib.rs"),
        make_src("PATH_SOURCE_MARKER").as_bytes(),
    )
    .unwrap();
    let path_slot = CacheSlot::path(&canon_local);
    let path_slot_dir = cache.slot_dir(&path_slot);
    write_atomic(&path_slot_dir.join("docs.json"), &json_bytes).unwrap();
    write_atomic(
        &path_slot_dir.join("source.json"),
        serde_json::json!({
            "crate_name": "semver",
            "version": "1.0.28",
            "origin": { "kind": "local_path", "path": canon_local },
            "source_path": canon_local,
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();

    // 2. Seed Git slot with its own `source/src/lib.rs`.
    let git_url = "https://github.com/example/semver.git";
    let git_slot = CacheSlot::git(git_url, "abcdef012345".to_owned());
    let git_slot_dir = cache.slot_dir(&git_slot);
    write_atomic(&git_slot_dir.join("docs.json"), &json_bytes).unwrap();
    write_atomic(
        &git_slot_dir.join("source/src/lib.rs"),
        make_src("GIT_SOURCE_MARKER").as_bytes(),
    )
    .unwrap();
    write_atomic(
        &git_slot_dir.join("source.json"),
        serde_json::json!({
            "crate_name": "semver",
            "version": "1.0.28",
            "origin": { "kind": "git", "url": git_url, "reference": "rev:abcdef012345", "commit": "abcdef012345" },
            "source_path": git_slot_dir.join("source"),
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();

    let http = MockHttp::start(|_| response("404 Not Found", b""));
    let endpoints = Endpoints {
        index: http.url(),
        docs: http.url(),
        archive: http.url(),
    };
    let server = McpServer::new(cache, DocsRsClient::with_endpoints(endpoints).unwrap());

    let mut p = get_item_params("semver", "75");
    p.include = Some(vec![IncludeSection::Source]);
    p.context_lines = Some(0);
    p.source = Some(SourceParam::Path {
        path: canon_local.display().to_string(),
        crate_name: None,
    });
    let path_md = server.lookup_item(p).await.unwrap();
    assert!(path_md.contains("PATH_SOURCE_MARKER"), "got:\n{path_md}");
    assert!(
        !path_md.contains("WRONG_REGISTRY_SOURCE"),
        "got:\n{path_md}"
    );

    let mut p = get_item_params("semver", "75");
    p.include = Some(vec![IncludeSection::Source]);
    p.context_lines = Some(0);
    p.source = Some(SourceParam::Git {
        url: git_url.to_owned(),
        branch: None,
        tag: None,
        rev: Some("abcdef012345".to_owned()),
        crate_name: None,
    });
    let git_md = server.lookup_item(p).await.unwrap();
    assert!(git_md.contains("GIT_SOURCE_MARKER"), "got:\n{git_md}");
    assert!(!git_md.contains("WRONG_REGISTRY_SOURCE"), "got:\n{git_md}");
}

#[tokio::test]
async fn get_item_include_source_fetches_missing_registry_crate_archive() {
    // Source text whose `src/lib.rs` covers `Version`'s span (158..164).
    let lib_rs = |marker: &str| {
        let mut lines: Vec<String> = (1..=180).map(|n| format!("// line {n}")).collect();
        lines[157] = format!("pub struct Version {{ /* {marker} */");
        lines[163] = "}".to_owned();
        lines.join("\n")
    };
    let archive = crate_archive(
        "pkg-0.1.0",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", &lib_rs("FETCHED_CRATE_ARCHIVE")),
        ],
    );
    let cksum = sha256_hex(&archive);
    let zero_cksum = "0".repeat(64);
    let served_zero_cksum = zero_cksum.clone();

    // `src-ok` and `src-local` serve a matching archive, `src-bad` a checksum mismatch, and
    // `src-down` HTTP 500.
    let server = MockHttp::start(move |path| {
        let index = |sum: &str| {
            let line = format!(r#"{{"name":"pkg","vers":"0.1.0","cksum":"{sum}","yanked":false}}"#);
            response("200 OK", line.as_bytes())
        };
        match path.rsplit('/').next().unwrap_or_default() {
            "src-ok" | "src-local" | "src-down" => index(&cksum),
            "src-bad" => index(&served_zero_cksum),
            "src-ok-0.1.0.crate" | "src-local-0.1.0.crate" | "src-bad-0.1.0.crate" => {
                response("200 OK", &archive)
            }
            _ => response("500 Internal Server Error", b""),
        }
    });

    let cache_dir = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let version = CrateVersion::new("0.1.0".parse().unwrap());
    let json_bytes = rustdoc::decode_bytes(SEMVER_V61).unwrap();
    let source_manifest = |name: &str| {
        let name: CrateName = name.parse().unwrap();
        write_atomic(&cache.crate_json_path(&name, &version), &json_bytes).unwrap();
        cache
            .crate_json_path(&name, &version)
            .with_file_name("source")
            .join("Cargo.toml")
    };
    let ok_manifest = source_manifest("src-ok");
    let bad_manifest = source_manifest("src-bad");
    let down_manifest = source_manifest("src-down");
    // `src-local` already has a cached source root, without a manifest.
    let local_lib = source_manifest("src-local")
        .with_file_name("src")
        .join("lib.rs");
    write_atomic(&local_lib, lib_rs("CACHED_SOURCE").as_bytes()).unwrap();

    let docs_rs = DocsRsClient::with_endpoints(Endpoints {
        index: server.url(),
        docs: server.url(),
        archive: server.url(),
    })
    .unwrap();
    let server = McpServer::new(cache, docs_rs);
    let get_source = |crate_name: &str| {
        let mut p = get_item_params(crate_name, "75");
        p.version = Some("0.1.0".to_owned());
        p.include = Some(vec![IncludeSection::Signature, IncludeSection::Source]);
        p.context_lines = Some(0);
        server.lookup_item(p)
    };

    let ok_md = get_source("src-ok").await.unwrap();
    assert!(ok_md.contains("FETCHED_CRATE_ARCHIVE"), "got:\n{ok_md}");
    assert!(ok_manifest.is_file());

    let local_md = get_source("src-local").await.unwrap();
    assert!(local_md.contains("CACHED_SOURCE"), "got:\n{local_md}");

    // A failed fetch keeps the signature and says why the source is missing.
    for (crate_name, manifest, cause) in [
        ("src-bad", &bad_manifest, zero_cksum.as_str()),
        ("src-down", &down_manifest, "HTTP 500"),
    ] {
        let md = get_source(crate_name).await.unwrap();
        assert!(md.contains("pub struct Version"), "got:\n{md}");
        assert!(md.contains(cause), "got:\n{md}");
        assert!(md.contains("cache_crate"), "got:\n{md}");
        assert!(!md.contains("FETCHED_CRATE_ARCHIVE"), "got:\n{md}");
        assert!(
            !manifest.exists(),
            "{crate_name} source must not be extracted"
        );
    }
}

#[tokio::test]
async fn docs_rs_client_caps_rustdoc_and_index_response_bodies() {
    let server = MockHttp::start(|path| {
        if path.ends_with("/json") {
            // Announces one byte more than the 512 MiB rustdoc JSON cap.
            b"HTTP/1.1 200 OK\r\nContent-Length: 536870913\r\nConnection: close\r\n\r\n".to_vec()
        } else {
            // Streams one byte more than the 32 MiB index cap, with no `Content-Length`.
            let mut out = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
            out.resize(out.len() + 32 * 1024 * 1024 + 1, b'x');
            out
        }
    });
    let client = DocsRsClient::with_endpoints(Endpoints {
        index: server.url(),
        docs: server.url(),
        archive: server.url(),
    })
    .unwrap();
    let name: CrateName = "capped".parse().unwrap();

    let docs_err = client
        .fetch_rustdoc_json(&name, &CrateVersion::new("1.0.0".parse().unwrap()))
        .await
        .unwrap_err();
    assert!(
        matches!(
            docs_err,
            SourceError::ResponseTooLarge {
                url: _,
                limit_bytes: 536_870_912
            }
        ),
        "got: {docs_err:?}"
    );
    let index_err = client
        .resolve_crate(&name, &VersionSpec::Latest)
        .await
        .unwrap_err();
    assert!(
        matches!(
            index_err,
            SourceError::ResponseTooLarge {
                url: _,
                limit_bytes: 33_554_432
            }
        ),
        "got: {index_err:?}"
    );
}
