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

#[test]
fn resolves_glob_reexports_and_package_lib_name_mismatch() {
    let json = br#"{
        "root": 0,
        "format_version": 61,
        "index": {
            "0": {
                "id": 0,
                "name": "md5",
                "visibility": "public",
                "inner": { "module": { "items": [1, 2] } }
            },
            "1": {
                "id": 1,
                "name": "private",
                "visibility": "default",
                "inner": { "module": { "items": [3] } }
            },
            "2": {
                "id": 2,
                "visibility": "public",
                "inner": {
                    "use": {
                        "source": "private",
                        "name": "private",
                        "id": 1,
                        "is_glob": true
                    }
                }
            },
            "3": {
                "id": 3,
                "name": "Md5",
                "visibility": "public",
                "docs": "MD5 hasher.",
                "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [] } }
            }
        },
        "paths": {
            "3": { "crate_id": 0, "path": ["md5", "private", "Md5"] }
        }
    }"#;

    let krate = rustdoc::parse_bytes(json).unwrap();
    let crate_name: CrateName = "md-5".parse().unwrap();
    let version = CrateVersion::new("0.10.6".parse().unwrap());

    for raw in ["md-5::Md5", "md_5::Md5", "md5::Md5", "Md5"] {
        let item_path: ItemPath = raw.parse().unwrap();
        let resolved = resolve_item(&krate, &crate_name, &version, &item_path)
            .unwrap_or_else(|err| panic!("failed to resolve `{raw}`: {err}"));
        let md = render_item(
            &krate,
            &crate_name,
            &version,
            &resolved,
            &[IncludeSection::Signature],
        );
        assert!(md.contains("pub struct Md5;"), "for `{raw}` got:\n{md}");
    }
}

#[test]
fn missing_item_names_the_external_glob_reexports_of_its_module() {
    // `facade` re-exports three items of other crates: `facade_core` with a glob, its `stream`
    // module by name, and `std::time::Duration`. Rustdoc lists those targets (9, 10, 13) in
    // `paths` only, and the hint prints that path, which names the crate. Targets 11 and 12
    // are stripped local items, in neither map.
    let json = br#"{
        "root": 0,
        "index": {
            "0": { "id": 0, "name": "facade", "visibility": "public",
                   "inner": { "module": { "items": [1, 2, 3, 4, 5, 6, 7] } } },
            "1": { "id": 1, "name": null, "visibility": "public",
                   "inner": { "use": { "source": "facade_core", "name": "facade_core", "id": 9, "is_glob": true } } },
            "2": { "id": 2, "name": "local", "visibility": "public",
                   "inner": { "module": { "items": [] } } },
            "3": { "id": 3, "name": "Local", "visibility": "public",
                   "inner": { "struct": { "kind": "unit", "generics": {}, "impls": [] } } },
            "4": { "id": 4, "name": null, "visibility": "public",
                   "inner": { "use": { "source": "self::reexported::stream", "name": "stream", "id": 10, "is_glob": false } } },
            "5": { "id": 5, "name": null, "visibility": "public",
                   "inner": { "use": { "source": "private::Hidden", "name": "Hidden", "id": 11, "is_glob": false } } },
            "6": { "id": 6, "name": null, "visibility": "public",
                   "inner": { "use": { "source": "private", "name": "private", "id": 12, "is_glob": true } } },
            "7": { "id": 7, "name": null, "visibility": "public",
                   "inner": { "use": { "source": "std::time::Duration", "name": "Duration", "id": 13, "is_glob": false } } }
        },
        "paths": {
            "9": { "crate_id": 1, "path": ["facade_core"] },
            "10": { "crate_id": 1, "path": ["facade_core", "stream"] },
            "13": { "crate_id": 2, "path": ["core", "time", "Duration"] }
        }
    }"#;
    let krate = rustdoc::parse_bytes(json).unwrap();
    let crate_name: CrateName = "facade".parse().unwrap();
    let version = CrateVersion::new("1.0.0".parse().unwrap());
    let not_found = |raw: &str| {
        let item_path: ItemPath = raw.parse().unwrap();
        match resolve_item(&krate, &crate_name, &version, &item_path) {
            Ok(found) => panic!("`{raw}` resolved to `{}`", found.path),
            Err(err) => err.to_string(),
        }
    };

    assert_eq!(
        not_found("facade::Thing"),
        "item `facade::Thing` not found in crate `facade` 1.0.0; this path re-exports \
         `facade_core::*` from another crate, where the item may be documented; \
         otherwise use `search_items` to find its path"
    );
    assert_eq!(
        not_found("facade::stream::Thing"),
        "item `facade::stream::Thing` not found in crate `facade` 1.0.0; this path re-exports \
         `facade_core::stream::*` from another crate, where the item may be documented; \
         otherwise use `search_items` to find its path"
    );
    assert_eq!(
        not_found("facade::Duration::from_secs"),
        "item `facade::Duration::from_secs` not found in crate `facade` 1.0.0; this path \
         re-exports `core::time::Duration::*` from the standard library, \
         which this server does not serve"
    );
    // A re-export of a stripped local item is not another crate.
    assert_eq!(
        not_found("facade::Hidden::new"),
        "item `facade::Hidden::new` not found in crate `facade` 1.0.0; \
         use `search_items` to find its path"
    );
    // The hint comes from the module where the path stops, and `local` re-exports nothing.
    assert_eq!(
        not_found("facade::local::Thing"),
        "item `facade::local::Thing` not found in crate `facade` 1.0.0; \
         use `search_items` to find its path"
    );
    // A missing member of a local type cannot come from a re-export.
    assert_eq!(
        not_found("facade::Local::nope"),
        "item `facade::Local::nope` not found in crate `facade` 1.0.0; \
         use `search_items` to find its path"
    );
}
