//! Offline tests for `search_items`, warm search latency, batch/ID `get_item`,
//! and safe cached/registry source reading.

use rmcp::handler::server::wrapper::Parameters;
use rust_docs_mcp::cache::{DEFAULT_LRU_CAPACITY, DocsCache, write_atomic};
use rust_docs_mcp::docs_rs::DocsRsClient;
use rust_docs_mcp::domain::{CrateName, CrateVersion};
use rust_docs_mcp::mcp::{GetItemParams, McpServer, ToolError};
use rust_docs_mcp::query::{IncludeSection, ItemSelector, resolve_selector};
use rust_docs_mcp::rustdoc::{self, Span};
use rust_docs_mcp::search::{
    DEFAULT_SEARCH_LIMIT, ItemKindFilter, SearchCache, SearchError, SearchIndex, SearchItemsParams,
    SearchMode, SearchQuery, format_results,
};
use rust_docs_mcp::source::{self, SourceReadError};
use std::fs;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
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
            kind: Some("struct".parse().unwrap()),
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
            kind: Some("variant".parse().unwrap()),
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

    // Validation errors on zero limit and invalid kind.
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
    assert!("not_a_kind".parse::<ItemKindFilter>().is_err());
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
            kind: Some("re-export".parse().unwrap()),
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
            kind: Some("struct".parse().unwrap()),
            path_filter: None,
            limit: 5,
        })
        .unwrap();
    assert!(globbed.hits.iter().any(|h| h.path == "facade::GlobItem"));
}

#[test]
fn search_cache_reuses_hot_index_and_evicts_dropped_crates() {
    let (krate, name, _) = semver_crate();
    let cache = SearchCache::new(NonZeroUsize::new(2).unwrap());

    let first = cache.get_or_build(&krate, &name);
    let second = cache.get_or_build(&krate, &name);
    assert!(Arc::ptr_eq(&first, &second));

    // Dropping the loaded `Arc<Crate>` causes the cached `SearchIndex` to be pruned on next access.
    let first_weak = Arc::downgrade(&first);
    drop(first);
    drop(second);
    drop(krate);

    let (reloaded, _, _) = semver_crate();
    let rebuilt = cache.get_or_build(&reloaded, &name);
    assert!(
        first_weak.upgrade().is_none(),
        "stale SearchIndex should have been evicted after its Crate was dropped"
    );
    assert!(Arc::ptr_eq(&rebuilt, &cache.get_or_build(&reloaded, &name)));
}

#[test]
fn warm_search_on_fixture_crate_stays_within_baseline_latency() {
    let (krate, name, _) = semver_crate();
    let index = SearchIndex::build(&krate, &name);

    let mut samples = Vec::with_capacity(20);
    for _ in 0..20 {
        let start = Instant::now();
        let res = index
            .search(&SearchQuery {
                query: Some("Verson"),
                mode: SearchMode::Fuzzy,
                kind: None,
                path_filter: None,
                limit: DEFAULT_SEARCH_LIMIT,
            })
            .unwrap();
        let elapsed = start.elapsed();
        assert_eq!(res.hits[0].path, "semver::Version");
        samples.push(elapsed);
    }
    samples.sort();
    let p95 = samples[18];
    assert!(
        p95 <= Duration::from_micros(8_700),
        "warm search p95 {:?} exceeded 8.7 ms baseline",
        p95
    );
}

#[test]
fn lookup_by_id_and_struct_field_resolves_canonical_paths() {
    let (krate, name, version) = semver_crate();

    // Inherent method ID (`151` = `VersionReq::parse`) not present in `krate.paths`.
    let method_sel: ItemSelector = "#151".parse().unwrap();
    let resolved_method = resolve_selector(&krate, &name, &version, &method_sel).unwrap();
    assert_eq!(resolved_method.path, "semver::VersionReq::parse");

    // Struct field path lookup (`semver::Version::major`).
    let field_sel: ItemSelector = "semver::Version::major".parse().unwrap();
    let resolved_field = resolve_selector(&krate, &name, &version, &field_sel).unwrap();
    assert_eq!(resolved_field.item.name.as_deref(), Some("major"));
    assert_eq!(resolved_field.item.kind_tag(), "field");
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

    let missing_cache = dir.path().join("no_cached_source");
    let found = source::find_source_root(&missing_cache, Some(&cargo_home), &name, &version);
    assert_eq!(found.as_deref(), Some(reg_crate.as_path()));

    // Cached source directory takes precedence over Cargo registry.
    let cached_src = dir.path().join("cached_source");
    fs::create_dir_all(&cached_src).unwrap();
    let found_cached = source::find_source_root(&cached_src, Some(&cargo_home), &name, &version);
    assert_eq!(found_cached.as_deref(), Some(cached_src.as_path()));

    // Valid span read with 1 context line.
    let span: Span =
        serde_json::from_str(r#"{"filename":"src/lib.rs","begin":[4,1],"end":[6,2]}"#).unwrap();
    let md = source::read_item_source(Some(&reg_crate), Some(&span), &name, &version, 1).unwrap();
    assert!(md.contains("## Source (`src/lib.rs:4-6`)"), "got:\n{md}");
    assert!(md.contains("3 | line3"), "got:\n{md}");
    assert!(md.contains("4 | pub struct Version {"), "got:\n{md}");
    assert!(md.contains("7 | line7"), "got:\n{md}");
    assert!(!md.contains("2 | line2"), "got:\n{md}");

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
                source::read_item_source(Some(&reg_crate), Some(&bad_span), &name, &version, 1),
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
            source::read_item_source(Some(&reg_crate), Some(&link_span), &name, &version, 0),
            Err(SourceReadError::UnsafeSpanPath { filename: _ })
        ));
    }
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
        })
        .await
        .unwrap_err();
    assert!(matches!(empty_err, ToolError::Query(_)));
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
        }))
        .await
        .unwrap();
    assert!(out.contains("itoa::Buffer"), "got:\n{out}");
}
