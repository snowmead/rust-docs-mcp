//! Offline tests for `search_items`, warm search latency, batch/ID `get_item`,
//! and safe cached/registry source reading.

use rmcp::handler::server::wrapper::Parameters;
use rust_docs_mcp::cache::{CacheSlot, DEFAULT_LRU_CAPACITY, DocsCache, write_atomic};
use rust_docs_mcp::cache_tools::SourceParam;
use rust_docs_mcp::docs_rs::DocsRsClient;
use rust_docs_mcp::domain::{CrateName, CrateVersion};
use rust_docs_mcp::mcp::{GetItemParams, MAX_BATCH_ITEMS, McpServer, ToolError};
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

const SEMVER_V61: &[u8] = include_bytes!("fixtures/semver-1.0.28-v61.json.zst");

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

    let server = McpServer::new(cache, DocsRsClient::new().unwrap());
    let md = server
        .lookup_item(GetItemParams {
            crate_name: "semver".to_owned(),
            version: Some("1.0.28".to_owned()),
            path: Some("75".to_owned()),
            items: None,
            include: Some(vec![IncludeSection::Signature, IncludeSection::Source]),
            context_lines: Some(2),
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        })
        .await
        .unwrap();
    assert!(md.contains("pub struct Version"), "got:\n{md}");
    assert!(
        md.contains("## Source (`src/lib.rs:158-164`)"),
        "got:\n{md}"
    );
    assert!(md.contains("156 | // line 156"), "got:\n{md}");
    assert!(md.contains("158 | pub struct Version {"), "got:\n{md}");
    assert!(md.contains("166 | // line 166"), "got:\n{md}");

    // Specifying both `path` and `items`, or neither, fails cleanly.
    let both_err = server
        .lookup_item(GetItemParams {
            crate_name: "semver".to_owned(),
            version: Some("1.0.28".to_owned()),
            path: Some("semver::Version".to_owned()),
            items: Some(vec!["semver::Op".to_owned()]),
            include: None,
            context_lines: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(both_err, ToolError::Query(_)));

    let empty_err = server
        .lookup_item(GetItemParams {
            crate_name: "semver".to_owned(),
            version: Some("1.0.28".to_owned()),
            path: None,
            items: Some(Vec::new()),
            include: None,
            context_lines: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(empty_err, ToolError::Query(_)));

    // Malformed entry inside a batch fails only that entry instead of aborting the batch.
    let partial = server
        .lookup_item(GetItemParams {
            crate_name: "semver".to_owned(),
            version: Some("1.0.28".to_owned()),
            path: None,
            items: Some(vec![
                "semver::Version".to_owned(),
                "a::::b".to_owned(),
                "semver::Op".to_owned(),
            ]),
            include: Some(vec![IncludeSection::Signature]),
            context_lines: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        })
        .await
        .unwrap();
    assert!(partial.contains("pub struct Version"), "got:\n{partial}");
    assert!(partial.contains("# a::::b\n\n*Error:"), "got:\n{partial}");
    assert!(partial.contains("pub enum Op"), "got:\n{partial}");

    // Batch size cap rejects requests exceeding MAX_BATCH_ITEMS.
    let too_many = server
        .lookup_item(GetItemParams {
            crate_name: "semver".to_owned(),
            version: Some("1.0.28".to_owned()),
            path: None,
            items: Some(vec!["semver::Version".to_owned(); MAX_BATCH_ITEMS + 1]),
            include: Some(vec![IncludeSection::Signature]),
            context_lines: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(too_many, ToolError::Query(_)));

    // context_lines is capped at MAX_CONTEXT_LINES even if caller requests 10_000.
    let capped_src = server
        .lookup_item(GetItemParams {
            crate_name: "semver".to_owned(),
            version: Some("1.0.28".to_owned()),
            path: Some("75".to_owned()),
            items: None,
            include: Some(vec![IncludeSection::Source]),
            context_lines: Some(10_000),
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        })
        .await
        .unwrap();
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

    let server = McpServer::new(cache, DocsRsClient::new().unwrap());

    let path_md = server
        .lookup_item(GetItemParams {
            crate_name: "semver".to_owned(),
            version: None,
            path: Some("75".to_owned()),
            items: None,
            include: Some(vec![IncludeSection::Source]),
            context_lines: Some(0),
            source: Some(SourceParam::Path {
                path: canon_local.display().to_string(),
                crate_name: None,
            }),
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        })
        .await
        .unwrap();
    assert!(path_md.contains("PATH_SOURCE_MARKER"), "got:\n{path_md}");
    assert!(
        !path_md.contains("WRONG_REGISTRY_SOURCE"),
        "got:\n{path_md}"
    );

    let git_md = server
        .lookup_item(GetItemParams {
            crate_name: "semver".to_owned(),
            version: None,
            path: Some("75".to_owned()),
            items: None,
            include: Some(vec![IncludeSection::Source]),
            context_lines: Some(0),
            source: Some(SourceParam::Git {
                url: git_url.to_owned(),
                branch: None,
                tag: None,
                rev: Some("abcdef012345".to_owned()),
                crate_name: None,
            }),
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        })
        .await
        .unwrap();
    assert!(git_md.contains("GIT_SOURCE_MARKER"), "got:\n{git_md}");
    assert!(!git_md.contains("WRONG_REGISTRY_SOURCE"), "got:\n{git_md}");
}

#[tokio::test]
async fn get_item_include_source_fetches_missing_registry_crate_archive() {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use sha2::{Digest as _, Sha256};
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use tar::{Builder, EntryType, Header};

    // Build a valid `.crate` tar.gz containing `src/lib.rs` covering `Version`'s span (158..164).
    let mut lines: Vec<String> = (1..=180).map(|n| format!("// line {n}")).collect();
    lines[157] = "pub struct Version { /* FETCHED_CRATE_ARCHIVE */".to_owned();
    lines[163] = "}".to_owned();
    let lib_src = lines.join("\n");

    let enc = GzEncoder::new(Vec::new(), Compression::fast());
    let mut builder = Builder::new(enc);
    let add_file = |b: &mut Builder<GzEncoder<Vec<u8>>>, path: &str, body: &[u8]| {
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Regular);
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, path, body).unwrap();
    };
    add_file(
        &mut builder,
        "docs-rs-src-demo-0.1.0/Cargo.toml",
        b"[package]\nname = \"docs-rs-src-demo\"\nversion = \"0.1.0\"\n",
    );
    add_file(
        &mut builder,
        "docs-rs-src-demo-0.1.0/src/lib.rs",
        lib_src.as_bytes(),
    );
    let archive_bytes = builder.into_inner().unwrap().finish().unwrap();
    let cksum: String = Sha256::digest(&archive_bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let index_body = format!(
        "{{\"name\":\"docs-rs-src-demo\",\"vers\":\"0.1.0\",\"cksum\":\"{cksum}\",\"yanked\":false}}\n"
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let archive_clone = archive_bytes.clone();
    let index_clone = index_body.clone();
    let server_thread = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 2048];
            let n = stream.read(&mut req_buf).unwrap();
            let req = String::from_utf8_lossy(&req_buf[..n]);
            let body: &[u8] = if req.contains(".crate") {
                &archive_clone
            } else {
                index_clone.as_bytes()
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        }
    });

    let cache_dir = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name: CrateName = "docs-rs-src-demo".parse().unwrap();
    let version = CrateVersion::new("0.1.0".parse().unwrap());
    let json_bytes = rustdoc::decode_bytes(SEMVER_V61).unwrap();
    write_atomic(&cache.crate_json_path(&name, &version), &json_bytes).unwrap();

    let base = format!("http://{addr}");
    let docs_rs = DocsRsClient::with_base_urls(base.clone(), base.clone(), base).unwrap();
    let server = McpServer::new(cache, docs_rs);

    let md = server
        .lookup_item(GetItemParams {
            crate_name: "docs-rs-src-demo".to_owned(),
            version: Some("0.1.0".to_owned()),
            path: Some("75".to_owned()),
            items: None,
            include: Some(vec![IncludeSection::Signature, IncludeSection::Source]),
            context_lines: Some(0),
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        })
        .await
        .unwrap();
    assert!(
        md.contains("FETCHED_CRATE_ARCHIVE"),
        "expected get_item to download and extract missing .crate source, got:\n{md}"
    );
    server_thread.join().unwrap();

    // When download fails (server now closed), mixed-section request gives actionable per-item error.
    let cache2 = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name2: CrateName = "docs-rs-src-offline".parse().unwrap();
    write_atomic(&cache2.crate_json_path(&name2, &version), &json_bytes).unwrap();
    let offline_md = server
        .lookup_item(GetItemParams {
            crate_name: "docs-rs-src-offline".to_owned(),
            version: Some("0.1.0".to_owned()),
            path: Some("75".to_owned()),
            items: None,
            include: Some(vec![IncludeSection::Signature, IncludeSection::Source]),
            context_lines: Some(0),
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        })
        .await
        .unwrap();
    assert!(
        offline_md.contains("cache_crate"),
        "expected actionable hint on offline source failure, got:\n{offline_md}"
    );
}
