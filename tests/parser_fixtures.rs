//! Parser and item-rendering tests across real docs.rs rustdoc JSON fixtures
//! (format versions v46, v53, v56, and v61) plus forward-compatibility checks.

use rust_docs_mcp::domain::{CrateName, CrateVersion, ItemPath};
use rust_docs_mcp::query::{IncludeSection, render_item, resolve_item};
use rust_docs_mcp::rustdoc;

const CFG_IF_V46: &[u8] = include_bytes!("fixtures/cfg-if-1.0.1-v46.json.zst");
const SEMVER_V53: &[u8] = include_bytes!("fixtures/semver-1.0.26-v53.json.zst");
const SEMVER_V56: &[u8] = include_bytes!("fixtures/semver-1.0.27-v56.json.zst");
const SEMVER_V61: &[u8] = include_bytes!("fixtures/semver-1.0.28-v61.json.zst");
const ITOA_V61: &[u8] = include_bytes!("fixtures/itoa-1.0.19-v61.json.zst");

#[test]
fn parses_real_fixtures_across_format_versions() {
    let cases: [(&[u8], u32, &str, &str, &str); 5] = [
        (CFG_IF_V46, 46, "cfg-if", "1.0.1", "cfg_if::cfg_if"),
        (SEMVER_V53, 53, "semver", "1.0.26", "semver::Version"),
        (SEMVER_V56, 56, "semver", "1.0.27", "semver::Version"),
        (SEMVER_V61, 61, "semver", "1.0.28", "semver::Version"),
        (ITOA_V61, 61, "itoa", "1.0.19", "itoa::Integer"),
    ];

    for (bytes, expected_fmt, crate_str, ver_str, path_str) in cases {
        let krate = rustdoc::parse_bytes(bytes).expect("fixture should parse");
        assert_eq!(
            krate.format_version, expected_fmt,
            "unexpected format version for {crate_str} {ver_str}"
        );

        let crate_name: CrateName = crate_str.parse().unwrap();
        let version = CrateVersion::new(ver_str.parse().unwrap());
        let item_path: ItemPath = path_str.parse().unwrap();

        let resolved = resolve_item(&krate, &crate_name, &version, &item_path)
            .expect("expected item to resolve");
        let md = render_item(
            &krate,
            &crate_name,
            &version,
            &resolved,
            &IncludeSection::default_set(),
        );
        assert!(md.contains("```rust\n"), "missing fenced Rust block: {md}");
    }
}

#[test]
fn resolves_reexports_omitted_root_associated_methods_and_sections() {
    let krate = rustdoc::parse_bytes(SEMVER_V61).unwrap();
    let crate_name: CrateName = "semver".parse().unwrap();
    let version = CrateVersion::new("1.0.28".parse().unwrap());

    // Re-export at crate root (`pub use crate::parse::Error`).
    let err_path: ItemPath = "semver::Error".parse().unwrap();
    let err_item = resolve_item(&krate, &crate_name, &version, &err_path).unwrap();
    let err_md = render_item(
        &krate,
        &crate_name,
        &version,
        &err_item,
        &[IncludeSection::Signature, IncludeSection::Docs],
    );
    assert!(err_md.contains("pub struct Error"));

    // Omitted crate prefix (`Version` -> `semver::Version`).
    let short_path: ItemPath = "Version".parse().unwrap();
    let ver_item = resolve_item(&krate, &crate_name, &version, &short_path).unwrap();
    let sig_only = render_item(
        &krate,
        &crate_name,
        &version,
        &ver_item,
        &[IncludeSection::Signature],
    );
    assert!(sig_only.contains("pub struct Version"));
    assert!(!sig_only.contains("## Docs"));
    assert!(!sig_only.contains("## Methods"));

    let with_methods = render_item(
        &krate,
        &crate_name,
        &version,
        &ver_item,
        &[IncludeSection::Methods],
    );
    assert!(with_methods.contains("## Methods"));
    assert!(with_methods.contains("fn parse("));

    // Associated method path (`semver::Version::parse`).
    let method_path: ItemPath = "semver::Version::parse".parse().unwrap();
    let method_item = resolve_item(&krate, &crate_name, &version, &method_path).unwrap();
    let method_md = render_item(
        &krate,
        &crate_name,
        &version,
        &method_item,
        &[IncludeSection::Signature, IncludeSection::Docs],
    );
    assert!(method_md.contains("pub fn parse("));
    assert!(method_md.contains("## Docs"));

    // Enum and variant.
    let op_path: ItemPath = "semver::Op".parse().unwrap();
    let op_item = resolve_item(&krate, &crate_name, &version, &op_path).unwrap();
    let op_md = render_item(
        &krate,
        &crate_name,
        &version,
        &op_item,
        &[IncludeSection::Signature],
    );
    assert!(op_md.contains("pub enum Op"));
    assert!(op_md.contains("Wildcard"));
}

#[test]
fn ignores_unknown_future_fields_and_enum_variants() {
    let future_json = br#"{
        "root": 0,
        "format_version": 99,
        "brand_new_top_field": {"nested": [1, 2, 3]},
        "index": {
            "0": {
                "id": 0,
                "name": "demo",
                "visibility": "future_vis_mode",
                "docs": "Root docs.",
                "future_item_field": true,
                "inner": { "module": { "items": [1, 2], "future_mod_flag": 42 } }
            },
            "1": {
                "id": 1,
                "name": "BrandNewItem",
                "visibility": "public",
                "inner": { "future_item_kind": { "x": 1 } }
            },
            "2": {
                "id": 2,
                "name": "weird_fn",
                "visibility": "public",
                "inner": {
                    "function": {
                        "sig": {
                            "inputs": [["arg", { "future_type_variant": [1, 2] }]],
                            "output": null,
                            "is_c_variadic": false
                        },
                        "generics": {
                            "params": [{ "name": "T", "kind": { "future_param": {} } }],
                            "where_predicates": [{ "future_pred": {} }]
                        },
                        "header": { "abi": { "FutureAbi": { "unwind": true } } },
                        "default_unstable": "2099"
                    }
                }
            }
        },
        "paths": {}
    }"#;

    let krate = rustdoc::parse_bytes(future_json).expect("future schema should parse leniently");
    assert_eq!(krate.format_version, 99);
    assert_eq!(
        krate
            .index
            .values()
            .find(|i| i.name.as_deref() == Some("BrandNewItem"))
            .map(|i| i.kind_tag()),
        Some("future_item_kind")
    );

    let crate_name: CrateName = "demo".parse().unwrap();
    let version = CrateVersion::new("0.1.0".parse().unwrap());
    let fn_path: ItemPath = "demo::weird_fn".parse().unwrap();
    let resolved = resolve_item(&krate, &crate_name, &version, &fn_path).unwrap();
    let md = render_item(
        &krate,
        &crate_name,
        &version,
        &resolved,
        &[IncludeSection::Signature],
    );
    assert!(md.contains("fn weird_fn<T>(arg: _)"));
}
