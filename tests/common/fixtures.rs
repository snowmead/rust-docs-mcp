#![allow(dead_code)]

use rust_docs_mcp::cache::{DEFAULT_LRU_CAPACITY, DocsCache, write_atomic};
use rust_docs_mcp::domain::{CrateName, CrateVersion};
use rust_docs_mcp::mcp::GetItemParams;
use rust_docs_mcp::rustdoc;
use std::path::Path;

pub(crate) const SEMVER_V61: &[u8] = include_bytes!("../fixtures/semver-1.0.28-v61.json.zst");

pub(crate) fn seed_semver(cache_root: &Path, version_str: &str) {
    let cache = DocsCache::new(cache_root.to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name: CrateName = "semver".parse().unwrap();
    let version = CrateVersion::new(version_str.parse().unwrap());
    let json_bytes = rustdoc::decode_bytes(SEMVER_V61).unwrap();
    write_atomic(&cache.crate_json_path(&name, &version), &json_bytes).unwrap();
}

pub(crate) fn get_item_params(crate_name: &str, path: &str) -> GetItemParams {
    GetItemParams {
        crate_name: crate_name.to_owned(),
        version: None,
        path: Some(path.to_owned()),
        items: None,
        include: None,
        context_lines: None,
        source: None,
        member: None,
        features: None,
        no_default_features: None,
        all_features: None,
    }
}
