//! Tests for once-a-day crates.io freshness checks on `latest` and semver ranges.

mod common;

use common::fixtures::get_item_params;
use common::mock_http::{MockHttp, response};
use rmcp::handler::server::wrapper::Parameters;
use rust_docs_mcp::cache::{
    CacheSlot, DEFAULT_LRU_CAPACITY, DocsCache, INDEX_CHECK_INTERVAL, write_atomic,
};
use rust_docs_mcp::cache_tools::{RemoveCrateParams, SourceParam, remove_crate};
use rust_docs_mcp::cli::call_tool;
use rust_docs_mcp::docs_rs::{DocsRsClient, Endpoints};
use rust_docs_mcp::domain::{CrateName, CrateVersion};
use rust_docs_mcp::mcp::McpServer;
use rust_docs_mcp::overview::{CrateOverviewParams, OverviewSection};
use rust_docs_mcp::search::SearchItemsParams;
use rust_docs_mcp::sources::FeatureOptions;
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

struct MockState {
    index_bodies: HashMap<String, Result<String, &'static str>>,
    docs_bodies: HashMap<(String, String), Result<Vec<u8>, &'static str>>,
    requests: Vec<String>,
}

struct TestRegistry {
    state: Arc<Mutex<MockState>>,
    http: MockHttp,
}

impl TestRegistry {
    fn start() -> Self {
        let state = Arc::new(Mutex::new(MockState {
            index_bodies: HashMap::new(),
            docs_bodies: HashMap::new(),
            requests: Vec::new(),
        }));
        let st = Arc::clone(&state);
        let http = MockHttp::start(move |path| {
            let mut guard = st.lock().unwrap();
            guard.requests.push(path.to_owned());
            if let Some(rest) = path.strip_prefix("/crate/") {
                let parts: Vec<&str> = rest.split('/').collect();
                if parts.len() == 3 && parts[2] == "json" {
                    let key = (parts[0].to_owned(), parts[1].to_owned());
                    return match guard.docs_bodies.get(&key) {
                        Some(Ok(bytes)) => response("200 OK", bytes),
                        Some(Err(status)) => response(status, b""),
                        None => response("404 Not Found", b""),
                    };
                }
            }
            if let Some(entry) = guard.index_bodies.get(path) {
                return match entry {
                    Ok(body) => response("200 OK", body.as_bytes()),
                    Err(status) => response(status, b""),
                };
            }
            response("404 Not Found", b"")
        });
        Self { state, http }
    }

    fn set_index(&self, crate_name: &str, body: Result<String, &'static str>) {
        let parsed: CrateName = crate_name.parse().unwrap();
        let route = format!("/{}", parsed.sparse_index_path());
        self.state.lock().unwrap().index_bodies.insert(route, body);
    }

    fn set_docs(&self, crate_name: &str, version: &str, body: Result<Vec<u8>, &'static str>) {
        self.state
            .lock()
            .unwrap()
            .docs_bodies
            .insert((crate_name.to_owned(), version.to_owned()), body);
    }

    fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().requests)
    }

    fn server(
        &self,
        cache_dir: &Path,
        check_interval: Duration,
        failure_ttl: Duration,
    ) -> McpServer {
        let cache = DocsCache::new(cache_dir.to_path_buf(), DEFAULT_LRU_CAPACITY);
        let client = DocsRsClient::with_endpoints(Endpoints {
            index: self.http.url(),
            docs: self.http.url(),
            archive: self.http.url(),
        })
        .unwrap()
        .with_index_check_interval(check_interval)
        .with_failure_ttl(failure_ttl);
        McpServer::new(cache, client)
    }
}

fn minimal_crate_json(name: &str, doc_marker: &str) -> Vec<u8> {
    format!(
        r#"{{
            "root": 0,
            "format_version": 53,
            "index": {{
                "0": {{ "id": 0, "crate_id": 0, "name": "{name}", "visibility": "public", "inner": {{ "module": {{ "is_crate": true, "items": [1] }} }} }},
                "1": {{ "id": 1, "crate_id": 0, "name": "Thing", "docs": "{doc_marker}", "visibility": "public", "inner": {{ "struct": {{ "kind": "unit", "generics": {{ "params": [], "where_predicates": [] }}, "impls": [] }} }} }}
            }},
            "paths": {{
                "0": {{ "crate_id": 0, "path": ["{name}"], "kind": "module" }},
                "1": {{ "crate_id": 0, "path": ["{name}", "Thing"], "kind": "struct" }}
            }}
        }}"#
    )
    .into_bytes()
}

fn index_entry(name: &str, vers: &str, yanked: bool, deps: &str) -> String {
    format!(r#"{{"name":"{name}","vers":"{vers}","yanked":{yanked},"deps":[{deps}]}}"#)
}

fn backdate_stored_index(cache_dir: &Path, crate_dir_name: &str, age: Duration) {
    let path = cache_dir.join("crates").join(crate_dir_name).join("index");
    let f = File::options().write(true).open(path).unwrap();
    f.set_modified(SystemTime::now() - age).unwrap();
}

#[tokio::test]
async fn daily_check_moves_latest_and_ranges_skips_yanked_and_preserves_index_on_partial_remove() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);

    let v1_json = minimal_crate_json("demo", "from 1.0.0");
    let v1_2_json = minimal_crate_json("demo", "from 1.2.0");
    let v2_json = minimal_crate_json("demo", "from 2.0.0");
    reg.set_index("demo", Ok(index_entry("demo", "1.0.0", false, "")));
    reg.set_docs("demo", "1.0.0", Ok(v1_json.clone()));
    reg.set_docs("demo", "1.2.0", Ok(v1_2_json));
    reg.set_docs("demo", "2.0.0", Ok(v2_json));

    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let name: CrateName = "demo".parse().unwrap();
    let v1 = CrateVersion::new("1.0.0".parse().unwrap());
    write_atomic(&cache.crate_json_path(&name, &v1), &v1_json).unwrap();

    // Exact version read makes 0 index requests and does not settle a daily index check.
    let s_exact = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let mut exact_params = get_item_params("demo", "demo::Thing");
    exact_params.version = Some("1.0.0".to_owned());
    let exact_out = s_exact.lookup_item(exact_params).await.unwrap();
    assert!(exact_out.contains("from 1.0.0"), "{exact_out}");
    assert!(reg.take_requests().is_empty());

    // First `latest` read on an unstamped crate checks once and settles on 1.0.0.
    let s1 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let first = s1
        .lookup_item(get_item_params("demo", "demo::Thing"))
        .await
        .unwrap();
    assert!(first.contains("from 1.0.0"), "{first}");
    assert_eq!(reg.take_requests(), vec!["/de/mo/demo"]);

    // Second process inside the day makes 0 requests even after index adds 1.2.0 and yanked 1.3.0.
    reg.set_index(
        "demo",
        Ok(format!(
            "{}\n{}\n{}",
            index_entry("demo", "1.0.0", false, ""),
            index_entry("demo", "1.2.0", false, ""),
            index_entry("demo", "1.3.0", true, ""),
        )),
    );
    let s2 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let second = s2
        .lookup_item(get_item_params("demo", "demo::Thing"))
        .await
        .unwrap();
    assert_eq!(second, first);
    assert!(reg.take_requests().is_empty());

    // Once due, `^1.0` checks once, skips yanked 1.3.0, and moves to 1.2.0.
    let s3 = reg.server(dir.path(), Duration::ZERO, long_ttl);
    let mut range_params = get_item_params("demo", "demo::Thing");
    range_params.version = Some("^1.0".to_owned());
    let moved_range = s3.lookup_item(range_params).await.unwrap();
    assert!(moved_range.contains("from 1.2.0"), "{moved_range}");
    assert_eq!(
        reg.take_requests(),
        vec!["/de/mo/demo", "/crate/demo/1.2.0/json"]
    );

    // After index adds 2.0.0 and day passes, `search_items` moves to 2.0.0.
    reg.set_index(
        "demo",
        Ok(format!(
            "{}\n{}\n{}",
            index_entry("demo", "1.0.0", false, ""),
            index_entry("demo", "1.2.0", false, ""),
            index_entry("demo", "2.0.0", false, ""),
        )),
    );
    backdate_stored_index(
        dir.path(),
        "demo",
        INDEX_CHECK_INTERVAL + Duration::from_secs(60),
    );
    let s4 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let search = s4
        .search_items(Parameters(SearchItemsParams {
            crate_name: "demo".into(),
            version: None,
            query: Some("Thing".into()),
            mode: None,
            kind: None,
            path: None,
            limit: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        }))
        .await
        .unwrap();
    assert!(search.text.contains("demo 2.0.0"), "{}", search.text);
    assert_eq!(
        reg.take_requests(),
        vec!["/de/mo/demo", "/crate/demo/2.0.0/json"]
    );

    // Removing ONE older version keeps the stored index so the next `latest` read makes 0 reqs.
    let rm_cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let rm_old = remove_crate(
        &rm_cache,
        RemoveCrateParams {
            crate_name: "demo".into(),
            version: Some("1.0.0".into()),
        },
    )
    .await
    .unwrap();
    assert!(rm_old.starts_with("Removed "), "{rm_old}");
    let s5 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let ov = s5
        .crate_overview(Parameters(CrateOverviewParams {
            crate_name: "demo".into(),
            version: Some("latest".into()),
            sections: Some(vec![OverviewSection::Structure]),
            max_depth: None,
            focus: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        }))
        .await
        .unwrap();
    assert!(ov.text.starts_with("# demo 2.0.0"), "{}", ov.text);
    assert!(
        reg.take_requests().is_empty(),
        "removing one version must keep stored index while other versions remain"
    );

    // Removing all remaining versions deletes the crate directory cleanly.
    let rm_all = remove_crate(
        &rm_cache,
        RemoveCrateParams {
            crate_name: "demo".into(),
            version: None,
        },
    )
    .await
    .unwrap();
    assert!(rm_all.starts_with("Removed "), "{rm_all}");
    assert!(!dir.path().join("crates/demo").exists());
}

#[tokio::test]
async fn stored_index_serves_multiple_specs_per_day_and_settles_yanked_and_missing() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);

    // 1. Seed `rand 0.8.4`. Day 1 index advertises 0.8.4, 0.8.8, 0.10.5.
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let rand_name: CrateName = "rand".parse().unwrap();
    write_atomic(
        &cache.crate_json_path(&rand_name, &CrateVersion::new("0.8.4".parse().unwrap())),
        &minimal_crate_json("rand", "rand 0.8.4"),
    )
    .unwrap();
    reg.set_index(
        "rand",
        Ok(format!(
            "{}\n{}\n{}",
            index_entry("rand", "0.8.4", false, ""),
            index_entry("rand", "0.8.8", false, ""),
            index_entry("rand", "0.10.5", false, ""),
        )),
    );
    reg.set_docs(
        "rand",
        "0.8.8",
        Ok(minimal_crate_json("rand", "rand 0.8.8")),
    );
    reg.set_docs(
        "rand",
        "0.10.5",
        Ok(minimal_crate_json("rand", "rand 0.10.5")),
    );

    // Day 1, call 1 (`latest`): 1 index req + 1 docs.rs req -> moves to 0.10.5.
    let s1 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let latest_d1 = s1
        .lookup_item(get_item_params("rand", "rand::Thing"))
        .await
        .unwrap();
    assert!(latest_d1.contains("rand 0.10.5"), "{latest_d1}");
    assert_eq!(
        reg.take_requests(),
        vec!["/ra/nd/rand", "/crate/rand/0.10.5/json"]
    );

    // Day 1, call 2 (`^0.8` in a new process): 0 index reqs + 1 docs.rs req -> moves to 0.8.8!
    let s2 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let mut req_08 = get_item_params("rand", "rand::Thing");
    req_08.version = Some("^0.8".to_owned());
    let range_d1 = s2.lookup_item(req_08.clone()).await.unwrap();
    assert!(range_d1.contains("rand 0.8.8"), "{range_d1}");
    assert_eq!(reg.take_requests(), vec!["/crate/rand/0.8.8/json"]);

    // Day 1, call 3 (`^0.8` again): 0 index reqs, 0 docs.rs reqs.
    let s3 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    assert_eq!(s3.lookup_item(req_08.clone()).await.unwrap(), range_d1);
    assert!(reg.take_requests().is_empty());

    // Day 2: index adds 0.8.9 and 0.10.6; backdate stored index past 24h.
    reg.set_index(
        "rand",
        Ok(format!(
            "{}\n{}\n{}\n{}\n{}",
            index_entry("rand", "0.8.4", false, ""),
            index_entry("rand", "0.8.8", false, ""),
            index_entry("rand", "0.8.9", false, ""),
            index_entry("rand", "0.10.5", false, ""),
            index_entry("rand", "0.10.6", false, ""),
        )),
    );
    reg.set_docs(
        "rand",
        "0.8.9",
        Ok(minimal_crate_json("rand", "rand 0.8.9")),
    );
    reg.set_docs(
        "rand",
        "0.10.6",
        Ok(minimal_crate_json("rand", "rand 0.10.6")),
    );
    backdate_stored_index(
        dir.path(),
        "rand",
        INDEX_CHECK_INTERVAL + Duration::from_secs(60),
    );

    // Day 2, call 1 (`latest`): 1 index req + 1 docs.rs req -> moves to 0.10.6.
    let s4 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let latest_d2 = s4
        .lookup_item(get_item_params("rand", "rand::Thing"))
        .await
        .unwrap();
    assert!(latest_d2.contains("rand 0.10.6"), "{latest_d2}");
    assert_eq!(
        reg.take_requests(),
        vec!["/ra/nd/rand", "/crate/rand/0.10.6/json"]
    );

    // Day 2, call 2 (`^0.8`): 0 index reqs + 1 docs.rs req -> moves to 0.8.9!
    let s5 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let range_d2 = s5.lookup_item(req_08).await.unwrap();
    assert!(range_d2.contains("rand 0.8.9"), "{range_d2}");
    assert_eq!(reg.take_requests(), vec!["/crate/rand/0.8.9/json"]);

    // 2. Yanked cached release (`tokio` at yanked 1.54.0, queried as `=1.54.0`) settles the index
    // for 24h (not a 5m failure), while `latest` on the same day resolves from the stored body.
    let tokio_name: CrateName = "tokio".parse().unwrap();
    write_atomic(
        &cache.crate_json_path(&tokio_name, &CrateVersion::new("1.54.0".parse().unwrap())),
        &minimal_crate_json("tokio", "tokio 1.54.0"),
    )
    .unwrap();
    reg.set_index(
        "tokio",
        Ok(format!(
            "{}\n{}",
            index_entry("tokio", "1.54.0", true, ""),
            index_entry("tokio", "1.54.1", false, ""),
        )),
    );
    reg.set_docs(
        "tokio",
        "1.54.1",
        Ok(minimal_crate_json("tokio", "tokio 1.54.1")),
    );

    let mut pinned_req = get_item_params("tokio", "tokio::Thing");
    pinned_req.version = Some("=1.54.0".to_owned());
    let s6 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, Duration::ZERO);
    let yanked_out = s6.lookup_item(pinned_req.clone()).await.unwrap();
    assert!(yanked_out.contains("tokio 1.54.0"), "{yanked_out}");
    assert_eq!(reg.take_requests(), vec!["/to/ki/tokio"]);

    // With failure_ttl = 0, a repeat `=1.54.0` still makes 0 requests because it settled for 24h.
    let s7 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, Duration::ZERO);
    assert_eq!(s7.lookup_item(pinned_req).await.unwrap(), yanked_out);
    assert!(reg.take_requests().is_empty());

    // Same-day `latest` resolves 1.54.1 from the stored index with 0 index requests.
    let s8 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, Duration::ZERO);
    let moved_tokio = s8
        .lookup_item(get_item_params("tokio", "tokio::Thing"))
        .await
        .unwrap();
    assert!(moved_tokio.contains("tokio 1.54.1"), "{moved_tokio}");
    assert_eq!(reg.take_requests(), vec!["/crate/tokio/1.54.1/json"]);
}

#[tokio::test]
async fn failed_freshness_preserves_warm_hops_and_backs_off_whole_cache() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);

    // Seed `clap 4.6.10` with `deps.json` and cached `clap_builder 4.6.10` (warm hop).
    let clap_json = br#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "clap", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "clap_builder::Thing", "name": "Thing", "id": 90, "is_glob": false } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["clap"], "kind": "module" },
            "90": { "crate_id": 1, "path": ["clap_builder", "Thing"], "kind": "struct" }
        }
    }"#;
    let clap_line = index_entry(
        "clap",
        "4.6.10",
        false,
        r#"{"name":"clap_builder","req":"=4.6.10","kind":"normal"}"#,
    );
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let clap_name: CrateName = "clap".parse().unwrap();
    let clap_ver = CrateVersion::new("4.6.10".parse().unwrap());
    let builder_name: CrateName = "clap_builder".parse().unwrap();
    write_atomic(&cache.crate_json_path(&clap_name, &clap_ver), clap_json).unwrap();
    write_atomic(
        &cache
            .slot_dir(&CacheSlot::registry(clap_name.clone(), clap_ver.clone()))
            .join("deps.json"),
        clap_line.as_bytes(),
    )
    .unwrap();
    write_atomic(
        &cache.crate_json_path(&builder_name, &clap_ver),
        &minimal_crate_json("clap_builder", "from clap_builder"),
    )
    .unwrap();

    // Seed a second due crate `serde 1.0.0` (no stored index yet).
    let serde_name: CrateName = "serde".parse().unwrap();
    write_atomic(
        &cache.crate_json_path(&serde_name, &CrateVersion::new("1.0.0".parse().unwrap())),
        &minimal_crate_json("serde", "from serde 1.0.0"),
    )
    .unwrap();

    // Index returns 503 for `clap`: warm hop MUST still resolve from disk!
    reg.set_index("clap", Err("503 Service Unavailable"));
    reg.set_index(
        "serde",
        Ok(format!(
            "{}\n{}",
            index_entry("serde", "1.0.0", false, ""),
            index_entry("serde", "1.1.0", false, ""),
        )),
    );
    reg.set_docs(
        "serde",
        "1.1.0",
        Ok(minimal_crate_json("serde", "from serde 1.1.0")),
    );

    let s1 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let hop_out = s1
        .lookup_item(get_item_params("clap", "clap::Thing"))
        .await
        .unwrap();
    assert!(hop_out.contains("from clap_builder"), "{hop_out}");
    assert_eq!(reg.take_requests(), vec!["/cl/ap/clap"]);

    // Whole-cache offline backoff: second due crate `serde` makes 0 index requests in the same
    // process AND in a new process!
    let serde_same = s1
        .lookup_item(get_item_params("serde", "serde::Thing"))
        .await
        .unwrap();
    assert!(serde_same.contains("from serde 1.0.0"), "{serde_same}");
    assert!(reg.take_requests().is_empty());

    let s2 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let serde_new_proc = s2
        .lookup_item(get_item_params("serde", "serde::Thing"))
        .await
        .unwrap();
    assert_eq!(serde_new_proc, serde_same);
    assert!(reg.take_requests().is_empty());

    // Once failure_ttl expires, `serde` checks and moves to 1.1.0.
    let s3 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, Duration::ZERO);
    let serde_moved = s3
        .lookup_item(get_item_params("serde", "serde::Thing"))
        .await
        .unwrap();
    assert!(serde_moved.contains("from serde 1.1.0"), "{serde_moved}");
    assert_eq!(
        reg.take_requests(),
        vec!["/se/rd/serde", "/crate/serde/1.1.0/json"]
    );
}

#[tokio::test]
async fn legacy_directory_name_reuses_one_dir_and_makes_zero_requests_after_first_read() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);

    // Seed legacy hyphenated directory `crates/serde-json/1.0.100/docs.json` while crates.io's
    // canonical package name is `serde_json` at 1.0.145.
    write_atomic(
        &dir.path().join("crates/serde-json/1.0.100/docs.json"),
        &minimal_crate_json("serde_json", "from 1.0.100"),
    )
    .unwrap();
    reg.set_index(
        "serde_json",
        Ok(format!(
            "{}\n{}",
            index_entry("serde_json", "1.0.100", false, ""),
            index_entry("serde_json", "1.0.145", false, ""),
        )),
    );
    reg.set_docs(
        "serde_json",
        "1.0.145",
        Ok(minimal_crate_json("serde_json", "from 1.0.145")),
    );

    // First read checks crates.io once (probing `serde-json` -> `serde_json`), upgrades to 1.0.145,
    // and keeps everything under the existing `crates/serde-json/` directory.
    let s1 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let first = s1
        .lookup_item(get_item_params("serde_json", "serde_json::Thing"))
        .await
        .unwrap();
    assert!(first.contains("from 1.0.145"), "{first}");
    assert_eq!(
        reg.take_requests(),
        vec![
            "/se/rd/serde-json",
            "/se/rd/serde_json",
            "/crate/serde_json/1.0.145/json",
        ]
    );
    assert!(!dir.path().join("crates/serde_json").exists());

    // Subsequent reads in new processes (both spellings) make 0 requests!
    for spelling in ["serde_json", "serde-json"] {
        let s = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
        let out = s
            .lookup_item(get_item_params(spelling, "serde_json::Thing"))
            .await
            .unwrap();
        assert_eq!(out, first);
        assert!(
            reg.take_requests().is_empty(),
            "legacy dir read via `{spelling}` must make 0 requests inside the day"
        );
    }
}

#[tokio::test]
async fn index_and_no_docs_fallbacks_preserve_stale_day_stamp_and_retry_after_failure_ttl() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);

    let v1_json = minimal_crate_json("alpha", "from 1.0.0");
    let v2_json = minimal_crate_json("alpha", "from 1.1.0");
    reg.set_index("alpha", Ok(index_entry("alpha", "1.0.0", false, "")));
    reg.set_docs("alpha", "1.0.0", Ok(v1_json));

    // Cold read caches 1.0.0 and stores the index body.
    let s0 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let cold = s0
        .lookup_item(get_item_params("alpha", "alpha::Thing"))
        .await
        .unwrap();
    assert!(cold.contains("from 1.0.0"), "{cold}");
    assert_eq!(
        reg.take_requests(),
        vec!["/al/ph/alpha", "/crate/alpha/1.0.0/json"]
    );

    // Backdate stored index past 24h; simulate index 503 outage.
    backdate_stored_index(
        dir.path(),
        "alpha",
        INDEX_CHECK_INTERVAL + Duration::from_secs(60),
    );
    reg.set_index("alpha", Err("503 Service Unavailable"));

    let s1 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let fallback1 = s1
        .lookup_item(get_item_params("alpha", "alpha::Thing"))
        .await
        .unwrap();
    assert!(fallback1.contains("from 1.0.0"), "{fallback1}");
    assert_eq!(reg.take_requests(), vec!["/al/ph/alpha"]);

    // Second process inside failure_ttl makes 0 requests.
    let s2 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    assert_eq!(
        s2.lookup_item(get_item_params("alpha", "alpha::Thing"))
            .await
            .unwrap(),
        fallback1
    );
    assert!(reg.take_requests().is_empty());

    // Index recovers with 1.1.0, docs.rs returns 500 -> falls back, does not settle index.
    reg.set_index(
        "alpha",
        Ok(format!(
            "{}\n{}",
            index_entry("alpha", "1.0.0", false, ""),
            index_entry("alpha", "1.1.0", false, ""),
        )),
    );
    reg.set_docs("alpha", "1.1.0", Err("500 Internal Server Error"));
    let s3a = reg.server(dir.path(), INDEX_CHECK_INTERVAL, Duration::ZERO);
    let err_500_out = s3a
        .lookup_item(get_item_params("alpha", "alpha::Thing"))
        .await
        .unwrap();
    assert!(err_500_out.contains("from 1.0.0"), "{err_500_out}");
    assert_eq!(
        reg.take_requests(),
        vec!["/al/ph/alpha", "/crate/alpha/1.1.0/json"]
    );

    // Docs.rs returns 404 (no JSON yet) -> falls back using the stored index, backs off via no-docs.
    reg.set_docs("alpha", "1.1.0", Err("404 Not Found"));
    let s3b = reg.server(dir.path(), INDEX_CHECK_INTERVAL, Duration::ZERO);
    let no_docs_out = s3b
        .lookup_item(get_item_params("alpha", "alpha::Thing"))
        .await
        .unwrap();
    assert!(no_docs_out.contains("from 1.0.0"), "{no_docs_out}");
    assert_eq!(reg.take_requests(), vec!["/crate/alpha/1.1.0/json"]);

    // Another process inside failure_ttl makes 0 requests.
    let s4 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    assert_eq!(
        s4.lookup_item(get_item_params("alpha", "alpha::Thing"))
            .await
            .unwrap(),
        no_docs_out
    );
    assert!(reg.take_requests().is_empty());

    // Once docs.rs serves 1.1.0 and failure_ttl expires, the stored index moves to 1.1.0.
    reg.set_docs("alpha", "1.1.0", Ok(v2_json));
    let s5 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, Duration::ZERO);
    let upgraded = s5
        .lookup_item(get_item_params("alpha", "alpha::Thing"))
        .await
        .unwrap();
    assert!(upgraded.contains("from 1.1.0"), "{upgraded}");
    assert_eq!(reg.take_requests(), vec!["/crate/alpha/1.1.0/json"]);

    // Now the stored index IS fresh, so another process inside the day makes 0 requests.
    let s6 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    assert_eq!(
        s6.lookup_item(get_item_params("alpha", "alpha::Thing"))
            .await
            .unwrap(),
        upgraded
    );
    assert!(reg.take_requests().is_empty());
}

#[tokio::test]
async fn cache_crate_follows_daily_rule_skips_local_build_and_keeps_explicit_features_cache_first()
{
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);

    reg.set_index("beta", Ok(index_entry("beta", "1.0.0", false, "")));
    reg.set_docs("beta", "1.0.0", Ok(minimal_crate_json("beta", "v1")));

    // 1. Cold `cache_crate` with `latest` caches 1.0.0 and stores the index.
    let s1 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let out1 = call_tool(
        s1,
        "cache_crate",
        r#"{"source":{"type":"registry","crate":"beta","version":"latest"}}"#,
    )
    .await
    .unwrap();
    assert!(out1.contains("Cached: beta 1.0.0"), "{out1}");
    assert_eq!(
        reg.take_requests(),
        vec!["/be/ta/beta", "/crate/beta/1.0.0/json"]
    );

    // 2. Index adds 1.1.0, but inside the day `cache_crate` without `force` makes 0 requests.
    reg.set_index(
        "beta",
        Ok(format!(
            "{}\n{}",
            index_entry("beta", "1.0.0", false, ""),
            index_entry("beta", "1.1.0", false, ""),
        )),
    );
    reg.set_docs("beta", "1.1.0", Err("404 Not Found"));
    let s2 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let out2 = call_tool(
        s2,
        "cache_crate",
        r#"{"source":{"type":"registry","crate":"beta","version":"latest"}}"#,
    )
    .await
    .unwrap();
    assert!(out2.contains("Already cached: beta 1.0.0"), "{out2}");
    assert!(reg.take_requests().is_empty());

    // 3a. Stale index + 503: falls back to cached 1.0.0.
    reg.set_index("beta", Err("503 Service Unavailable"));
    let s3a = reg.server(dir.path(), Duration::ZERO, long_ttl);
    let out3a = call_tool(
        s3a,
        "cache_crate",
        r#"{"source":{"type":"registry","crate":"beta","version":"latest"}}"#,
    )
    .await
    .unwrap();
    assert!(out3a.contains("Already cached: beta 1.0.0"), "{out3a}");
    assert_eq!(reg.take_requests(), vec!["/be/ta/beta"]);

    // 3b. Stale index + 1.1.0 has no docs.rs JSON: NO local nightly build, falls back to 1.0.0.
    reg.set_index(
        "beta",
        Ok(format!(
            "{}\n{}",
            index_entry("beta", "1.0.0", false, ""),
            index_entry("beta", "1.1.0", false, ""),
        )),
    );
    let s3b = reg.server(dir.path(), Duration::ZERO, Duration::ZERO);
    let out3b = call_tool(
        s3b,
        "cache_crate",
        r#"{"source":{"type":"registry","crate":"beta","version":"latest"}}"#,
    )
    .await
    .unwrap();
    assert!(out3b.contains("Already cached: beta 1.0.0"), "{out3b}");
    assert_eq!(
        reg.take_requests(),
        vec!["/be/ta/beta", "/crate/beta/1.1.0/json"]
    );

    // 4. Explicit feature build with `latest` and `force: false` stays cache-first even when
    // due and when a newer release exists (no local nightly build, offline returns Already cached).
    let feat_key = FeatureOptions::new(Some(vec!["std".into()]), None, None)
        .unwrap()
        .variant_key()
        .unwrap()
        .unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let beta_slot = CacheSlot::registry(
        "beta".parse().unwrap(),
        CrateVersion::new("1.0.0".parse().unwrap()),
    );
    write_atomic(
        &cache.slot_variant_json_path(&beta_slot, None, Some(&feat_key)),
        &minimal_crate_json("beta", "v1 std"),
    )
    .unwrap();
    let s_feat = reg.server(dir.path(), Duration::ZERO, Duration::ZERO);
    let out_feat = call_tool(
        s_feat,
        "cache_crate",
        r#"{"source":{"type":"registry","crate":"beta","version":"latest"},"features":["std"]}"#,
    )
    .await
    .unwrap();
    assert!(
        out_feat.contains("Already cached: beta 1.0.0"),
        "{out_feat}"
    );
    assert!(
        reg.take_requests().is_empty(),
        "explicit-feature cache_crate must stay cache-first"
    );

    // 5. Once docs.rs serves 1.1.0, `cache_crate` (auto) moves to 1.1.0 and writes `source.json`.
    reg.set_docs("beta", "1.1.0", Ok(minimal_crate_json("beta", "v1.1")));
    let s4 = reg.server(dir.path(), Duration::ZERO, Duration::ZERO);
    let out4 = call_tool(
        s4,
        "cache_crate",
        r#"{"source":{"type":"registry","crate":"beta","version":"latest"}}"#,
    )
    .await
    .unwrap();
    assert!(out4.contains("Cached: beta 1.1.0"), "{out4}");
    assert_eq!(
        reg.take_requests(),
        vec!["/be/ta/beta", "/crate/beta/1.1.0/json"]
    );
    assert!(dir.path().join("crates/beta/1.1.0/source.json").is_file());

    // 6. `force: true` ignores the fresh stored index and re-checks & re-downloads immediately.
    let s5 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let out5 = call_tool(
        s5,
        "cache_crate",
        r#"{"source":{"type":"registry","crate":"beta","version":"latest"},"force":true}"#,
    )
    .await
    .unwrap();
    assert!(out5.contains("Cached: beta 1.1.0"), "{out5}");
    assert_eq!(
        reg.take_requests(),
        vec!["/be/ta/beta", "/crate/beta/1.1.0/json"]
    );
}

#[tokio::test]
async fn reexport_hops_and_git_and_path_sources_never_ask_crates_io() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);

    // 1. Re-export hop stays cache-first: parent `facade` is settled, `dep_lib` has NO stored
    // index and crates.io advertises newer `dep_lib 1.1.0`, yet hopping makes 0 index requests.
    let facade_json = br#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "facade", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_lib::Thing", "name": "Thing", "id": 90, "is_glob": false } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["facade"], "kind": "module" },
            "90": { "crate_id": 1, "path": ["dep_lib", "Thing"], "kind": "struct" }
        }
    }"#;
    let dep_v1 = minimal_crate_json("dep_lib", "from dep 1.0.0");
    let facade_line = index_entry(
        "facade",
        "1.0.0",
        false,
        r#"{"name":"dep_lib","req":"^1.0","kind":"normal"}"#,
    );
    reg.set_index("facade", Ok(facade_line.clone()));
    reg.set_docs("facade", "1.0.0", Ok(facade_json.to_vec()));
    reg.set_index(
        "dep_lib",
        Ok(format!(
            "{}\n{}",
            index_entry("dep_lib", "1.0.0", false, ""),
            index_entry("dep_lib", "1.1.0", false, ""),
        )),
    );
    reg.set_docs(
        "dep_lib",
        "1.1.0",
        Ok(minimal_crate_json("dep_lib", "from dep 1.1.0")),
    );

    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let dep_name: CrateName = "dep_lib".parse().unwrap();
    let dep_ver = CrateVersion::new("1.0.0".parse().unwrap());
    write_atomic(&cache.crate_json_path(&dep_name, &dep_ver), &dep_v1).unwrap();

    // Warm `facade` via cold read (stores `facade` index and `deps.json`), then verify second read
    // makes 0 requests even though `dep_lib` has no stored index and a newer release exists.
    let s0 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let first_hop = s0
        .lookup_item(get_item_params("facade", "facade::Thing"))
        .await
        .unwrap();
    assert!(first_hop.contains("from dep 1.0.0"), "{first_hop}");
    assert_eq!(
        reg.take_requests(),
        vec!["/fa/ca/facade", "/crate/facade/1.0.0/json"]
    );

    let s1 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let hop_out = s1
        .lookup_item(get_item_params("facade", "facade::Thing"))
        .await
        .unwrap();
    assert_eq!(hop_out, first_hop);
    assert!(
        reg.take_requests().is_empty(),
        "re-export hop must stay cache-first without asking crates.io"
    );

    // 2. Local-path crate NEVER asks crates.io even with check_interval = 0.
    let local_dir = TempDir::new().unwrap();
    fs::write(
        local_dir.path().join("Cargo.toml"),
        "[package]\nname = \"local_pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::create_dir_all(local_dir.path().join("src")).unwrap();
    fs::write(
        local_dir.path().join("src/lib.rs"),
        "pub struct LocalItem;\n",
    )
    .unwrap();
    let canon = fs::canonicalize(local_dir.path()).unwrap();
    let path_slot = CacheSlot::path(&canon);
    let path_json = minimal_crate_json("local_pkg", "from local path");
    write_atomic(
        &cache.slot_variant_json_path(&path_slot, None, None),
        &path_json,
    )
    .unwrap();
    let meta = format!(
        r#"{{"origin":{{"kind":"local_path","path":"{}"}},"crate_name":"local_pkg","version":"0.1.0"}}"#,
        canon.display()
    );
    write_atomic(
        &cache.slot_dir(&path_slot).join("source.json"),
        meta.as_bytes(),
    )
    .unwrap();

    let s3 = reg.server(dir.path(), Duration::ZERO, long_ttl);
    let mut path_params = get_item_params("local_pkg", "local_pkg::Thing");
    path_params.source = Some(SourceParam::Path {
        path: local_dir.path().display().to_string(),
        crate_name: None,
    });
    let path_out = s3.lookup_item(path_params).await.unwrap();
    assert!(path_out.contains("from local path"), "{path_out}");
    assert!(
        reg.take_requests().is_empty(),
        "local-path read must never ask crates.io"
    );

    // 3. Git crate NEVER asks crates.io even with check_interval = 0.
    let git_url = "https://example.invalid/org/git_pkg.git";
    let commit = "1234567890abcdef1234567890abcdef12345678";
    let git_slot = CacheSlot::git(git_url, commit[..12].to_owned());
    let git_json = minimal_crate_json("git_pkg", "from git source");
    write_atomic(
        &cache.slot_variant_json_path(&git_slot, None, None),
        &git_json,
    )
    .unwrap();
    let git_meta = format!(
        r#"{{"origin":{{"kind":"git","url":"{git_url}","reference":"branch:main","commit":"{commit}"}},"crate_name":"git_pkg","version":"0.1.0"}}"#
    );
    write_atomic(
        &cache.slot_dir(&git_slot).join("source.json"),
        git_meta.as_bytes(),
    )
    .unwrap();

    let s4 = reg.server(dir.path(), Duration::ZERO, long_ttl);
    let mut git_params = get_item_params("git_pkg", "git_pkg::Thing");
    git_params.source = Some(SourceParam::Git {
        url: git_url.to_owned(),
        branch: Some("main".to_owned()),
        tag: None,
        rev: None,
        crate_name: None,
    });
    let git_out = s4.lookup_item(git_params).await.unwrap();
    assert!(git_out.contains("from git source"), "{git_out}");
    assert!(
        reg.take_requests().is_empty(),
        "git read must never ask crates.io"
    );
}

#[tokio::test]
async fn corrupt_fresh_index_is_treated_as_due_for_warm_and_cold_reads() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);

    // Warm read with empty fresh `index` treats the crate as due and moves to 1.1.0.
    let name: CrateName = "corrupt".parse().unwrap();
    write_atomic(
        &cache.crate_json_path(&name, &CrateVersion::new("1.0.0".parse().unwrap())),
        &minimal_crate_json("corrupt", "from 1.0.0"),
    )
    .unwrap();
    write_atomic(&dir.path().join("crates/corrupt/index"), b"").unwrap();
    reg.set_index(
        "corrupt",
        Ok(format!(
            "{}\n{}",
            index_entry("corrupt", "1.0.0", false, ""),
            index_entry("corrupt", "1.1.0", false, ""),
        )),
    );
    reg.set_docs(
        "corrupt",
        "1.1.0",
        Ok(minimal_crate_json("corrupt", "from 1.1.0")),
    );

    let s1 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let out1 = s1
        .lookup_item(get_item_params("corrupt", "corrupt::Thing"))
        .await
        .unwrap();
    assert!(out1.contains("from 1.1.0"), "{out1}");
    assert_eq!(
        reg.take_requests(),
        vec!["/co/rr/corrupt", "/crate/corrupt/1.1.0/json"]
    );

    // Warm read with garbage fresh `index` also refetches and moves to 1.2.0.
    write_atomic(
        &dir.path().join("crates/corrupt/index"),
        b"not json\n{\"vers\":\"bogus\"}\n",
    )
    .unwrap();
    reg.set_index(
        "corrupt",
        Ok(format!(
            "{}\n{}\n{}",
            index_entry("corrupt", "1.0.0", false, ""),
            index_entry("corrupt", "1.1.0", false, ""),
            index_entry("corrupt", "1.2.0", false, ""),
        )),
    );
    reg.set_docs(
        "corrupt",
        "1.2.0",
        Ok(minimal_crate_json("corrupt", "from 1.2.0")),
    );

    let s2 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let out2 = s2
        .lookup_item(get_item_params("corrupt", "corrupt::Thing"))
        .await
        .unwrap();
    assert!(out2.contains("from 1.2.0"), "{out2}");
    assert_eq!(
        reg.take_requests(),
        vec!["/co/rr/corrupt", "/crate/corrupt/1.2.0/json"]
    );

    // Warm read with truncated (cut-in-half) fresh `index` also refetches and moves to 1.3.0.
    write_atomic(
        &dir.path().join("crates/corrupt/index"),
        format!(
            "{}\n{{\"name\":\"corrupt\",\"vers\":\"1.3",
            index_entry("corrupt", "1.0.0", false, "")
        )
        .as_bytes(),
    )
    .unwrap();
    reg.set_index(
        "corrupt",
        Ok(format!(
            "{}\n{}\n{}\n{}",
            index_entry("corrupt", "1.0.0", false, ""),
            index_entry("corrupt", "1.1.0", false, ""),
            index_entry("corrupt", "1.2.0", false, ""),
            index_entry("corrupt", "1.3.0", false, ""),
        )),
    );
    reg.set_docs(
        "corrupt",
        "1.3.0",
        Ok(minimal_crate_json("corrupt", "from 1.3.0")),
    );

    let s2b = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let out2b = s2b
        .lookup_item(get_item_params("corrupt", "corrupt::Thing"))
        .await
        .unwrap();
    assert!(out2b.contains("from 1.3.0"), "{out2b}");
    assert_eq!(
        reg.take_requests(),
        vec!["/co/rr/corrupt", "/crate/corrupt/1.3.0/json"]
    );

    // Cold range read with garbage fresh `index` refetches instead of erroring.
    write_atomic(
        &dir.path().join("crates/cold_corrupt/index"),
        b"{\"truncated\":\n",
    )
    .unwrap();
    reg.set_index(
        "cold_corrupt",
        Ok(index_entry("cold_corrupt", "0.5.0", false, "")),
    );
    reg.set_docs(
        "cold_corrupt",
        "0.5.0",
        Ok(minimal_crate_json("cold_corrupt", "from 0.5.0")),
    );

    let s3 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let mut range = get_item_params("cold_corrupt", "cold_corrupt::Thing");
    range.version = Some("^0.5".to_owned());
    let cold_out = s3.lookup_item(range).await.unwrap();
    assert!(cold_out.contains("from 0.5.0"), "{cold_out}");
    assert_eq!(
        reg.take_requests(),
        vec!["/co/ld/cold_corrupt", "/crate/cold_corrupt/0.5.0/json"]
    );
}

#[tokio::test]
async fn upgrade_404_backs_off_via_no_docs_and_transport_failure_via_index_offline() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);

    // 1. docs.rs 404 writes slot `no-docs` (not `index-offline`) and stops retries until expiry.
    let nodocs: CrateName = "nodocs".parse().unwrap();
    let sibling: CrateName = "sibling".parse().unwrap();
    let v1 = CrateVersion::new("1.0.0".parse().unwrap());
    write_atomic(
        &cache.crate_json_path(&nodocs, &v1),
        &minimal_crate_json("nodocs", "nodocs 1.0.0"),
    )
    .unwrap();
    write_atomic(
        &cache.crate_json_path(&sibling, &v1),
        &minimal_crate_json("sibling", "sibling 1.0.0"),
    )
    .unwrap();
    reg.set_index(
        "nodocs",
        Ok(format!(
            "{}\n{}",
            index_entry("nodocs", "1.0.0", false, ""),
            index_entry("nodocs", "1.1.0", false, ""),
        )),
    );
    reg.set_docs("nodocs", "1.1.0", Err("404 Not Found"));
    reg.set_index("sibling", Ok(index_entry("sibling", "1.0.0", false, "")));

    let s1 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let out1 = s1
        .lookup_item(get_item_params("nodocs", "nodocs::Thing"))
        .await
        .unwrap();
    assert!(out1.contains("nodocs 1.0.0"), "{out1}");
    assert_eq!(
        reg.take_requests(),
        vec!["/no/do/nodocs", "/crate/nodocs/1.1.0/json"]
    );

    // Repeat read inside `failure_ttl` makes 0 requests, while another crate still checks.
    let s2 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    assert_eq!(
        s2.lookup_item(get_item_params("nodocs", "nodocs::Thing"))
            .await
            .unwrap(),
        out1
    );
    assert!(reg.take_requests().is_empty());
    let _ = s2
        .lookup_item(get_item_params("sibling", "sibling::Thing"))
        .await
        .unwrap();
    assert_eq!(reg.take_requests(), vec!["/si/bl/sibling"]);

    // Once `no-docs` expires, stored index moves to 1.1.0 with 0 index requests.
    reg.set_docs(
        "nodocs",
        "1.1.0",
        Ok(minimal_crate_json("nodocs", "nodocs 1.1.0")),
    );
    let s3 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, Duration::ZERO);
    let out3 = s3
        .lookup_item(get_item_params("nodocs", "nodocs::Thing"))
        .await
        .unwrap();
    assert!(out3.contains("nodocs 1.1.0"), "{out3}");
    assert_eq!(reg.take_requests(), vec!["/crate/nodocs/1.1.0/json"]);

    // 2. Transport failure on docs.rs writes `index-offline` (not `no-docs`) and backs off all crates.
    let dead_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let trans: CrateName = "trans".parse().unwrap();
    let bystander: CrateName = "bystander".parse().unwrap();
    write_atomic(
        &cache.crate_json_path(&trans, &v1),
        &minimal_crate_json("trans", "trans 1.0.0"),
    )
    .unwrap();
    write_atomic(
        &cache.crate_json_path(&bystander, &v1),
        &minimal_crate_json("bystander", "bystander 1.0.0"),
    )
    .unwrap();
    reg.set_index(
        "trans",
        Ok(format!(
            "{}\n{}",
            index_entry("trans", "1.0.0", false, ""),
            index_entry("trans", "1.1.0", false, ""),
        )),
    );
    reg.set_docs(
        "trans",
        "1.1.0",
        Ok(minimal_crate_json("trans", "trans 1.1.0")),
    );
    reg.set_index(
        "bystander",
        Ok(format!(
            "{}\n{}",
            index_entry("bystander", "1.0.0", false, ""),
            index_entry("bystander", "1.1.0", false, ""),
        )),
    );

    let broken_client = DocsRsClient::with_endpoints(Endpoints {
        index: reg.http.url(),
        docs: format!("http://127.0.0.1:{dead_port}"),
        archive: reg.http.url(),
    })
    .unwrap()
    .with_index_check_interval(INDEX_CHECK_INTERVAL)
    .with_failure_ttl(long_ttl);
    let broken_server = McpServer::new(
        DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        broken_client,
    );
    let fb = broken_server
        .lookup_item(get_item_params("trans", "trans::Thing"))
        .await
        .unwrap();
    assert!(fb.contains("trans 1.0.0"), "{fb}");
    assert_eq!(reg.take_requests(), vec!["/tr/an/trans"]);

    // Inside `failure_ttl`, both `trans` and `bystander` make 0 requests even with working endpoints.
    let s4 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    assert_eq!(
        s4.lookup_item(get_item_params("trans", "trans::Thing"))
            .await
            .unwrap(),
        fb
    );
    let by = s4
        .lookup_item(get_item_params("bystander", "bystander::Thing"))
        .await
        .unwrap();
    assert!(by.contains("bystander 1.0.0"), "{by}");
    assert!(reg.take_requests().is_empty());

    // Once `index-offline` expires, `trans` upgrades from the stored index with 0 index requests.
    let s5 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, Duration::ZERO);
    let moved = s5
        .lookup_item(get_item_params("trans", "trans::Thing"))
        .await
        .unwrap();
    assert!(moved.contains("trans 1.1.0"), "{moved}");
    assert_eq!(reg.take_requests(), vec!["/crate/trans/1.1.0/json"]);
}

#[tokio::test]
async fn hop_after_move_from_stored_index_makes_zero_index_requests_for_parent() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);

    let parent: CrateName = "parent".parse().unwrap();
    let child: CrateName = "child".parse().unwrap();
    let v1 = CrateVersion::new("1.0.0".parse().unwrap());
    write_atomic(
        &cache.crate_json_path(&parent, &v1),
        &minimal_crate_json("parent", "from parent 1.0.0"),
    )
    .unwrap();
    write_atomic(
        &cache.crate_json_path(&child, &v1),
        &minimal_crate_json("child", "from child 1.0.0"),
    )
    .unwrap();

    // Fresh stored index lists 1.1.0 depending on `child ^1.0`; no `deps.json` exists for 1.1.0.
    let stored = format!(
        "{}\n{}",
        index_entry("parent", "1.0.0", false, ""),
        index_entry(
            "parent",
            "1.1.0",
            false,
            r#"{"name":"child","req":"^1.0","kind":"normal"}"#,
        ),
    );
    write_atomic(&dir.path().join("crates/parent/index"), stored.as_bytes()).unwrap();

    let parent_v2_json = br#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "parent", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "child::Thing", "name": "Thing", "id": 90, "is_glob": false } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["parent"], "kind": "module" },
            "90": { "crate_id": 1, "path": ["child", "Thing"], "kind": "struct" }
        }
    }"#;
    reg.set_docs("parent", "1.1.0", Ok(parent_v2_json.to_vec()));

    let server = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let out = server
        .lookup_item(get_item_params("parent", "parent::Thing"))
        .await
        .unwrap();
    assert!(out.contains("from child 1.0.0"), "{out}");
    assert_eq!(reg.take_requests(), vec!["/crate/parent/1.1.0/json"]);
    assert!(dir.path().join("crates/parent/1.1.0/deps.json").is_file());
}

#[tokio::test]
async fn explicit_features_cache_crate_picks_auto_version_over_older_variant_only() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);

    let std_key = FeatureOptions::new(Some(vec!["std".into()]), None, None)
        .unwrap()
        .variant_key()
        .unwrap()
        .unwrap();
    let name: CrateName = "anyhow".parse().unwrap();
    let v99 = CrateVersion::new("1.0.99".parse().unwrap());
    let v105 = CrateVersion::new("1.0.105".parse().unwrap());

    // 1.0.99 has ONLY a `std` variant; 1.0.105 has auto docs and cached source to build `std`.
    let slot_99 = CacheSlot::registry(name.clone(), v99);
    write_atomic(
        &cache.slot_variant_json_path(&slot_99, None, Some(&std_key)),
        &minimal_crate_json("anyhow", "std 1.0.99"),
    )
    .unwrap();
    let slot_105 = CacheSlot::registry(name.clone(), v105.clone());
    write_atomic(
        &cache.crate_json_path(&name, &v105),
        &minimal_crate_json("anyhow", "auto 1.0.105"),
    )
    .unwrap();
    let src_dir = cache.slot_dir(&slot_105).join("source");
    write_atomic(
        &src_dir.join("Cargo.toml"),
        b"[package]\nname = \"anyhow\"\nversion = \"1.0.105\"\nedition = \"2021\"\n\n[features]\nstd = []\n",
    )
    .unwrap();
    write_atomic(&src_dir.join("src/lib.rs"), b"pub struct Error;\n").unwrap();

    // Even when due and 1.0.106 exists on crates.io, explicit features keep 1.2.2 logic -> 1.0.105.
    reg.set_index(
        "anyhow",
        Ok(format!(
            "{}\n{}\n{}",
            index_entry("anyhow", "1.0.99", false, ""),
            index_entry("anyhow", "1.0.105", false, ""),
            index_entry("anyhow", "1.0.106", false, ""),
        )),
    );

    let server = reg.server(dir.path(), Duration::ZERO, Duration::ZERO);
    let out = call_tool(
        server,
        "cache_crate",
        r#"{"source":{"type":"registry","crate":"anyhow","version":"latest"},"features":["std"]}"#,
    )
    .await
    .unwrap();
    assert!(out.contains("Cached: anyhow 1.0.105"), "{out}");
    assert!(
        reg.take_requests().is_empty(),
        "explicit-feature cache_crate must keep 1.2.2 cache-first resolution"
    );
}

#[tokio::test]
async fn unparsable_upgrade_falls_back_to_cached_and_backs_off() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);

    let name: CrateName = "badjson".parse().unwrap();
    let v1 = CrateVersion::new("1.0.0".parse().unwrap());
    write_atomic(
        &cache.crate_json_path(&name, &v1),
        &minimal_crate_json("badjson", "from 1.0.0"),
    )
    .unwrap();
    reg.set_index(
        "badjson",
        Ok(format!(
            "{}\n{}",
            index_entry("badjson", "1.0.0", false, ""),
            index_entry("badjson", "1.1.0", false, ""),
        )),
    );
    reg.set_docs("badjson", "1.1.0", Ok(b"{not valid rustdoc json".to_vec()));

    // Read falls back to cached 1.0.0 and backs off subsequent reads.
    let s1 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let out1 = s1
        .lookup_item(get_item_params("badjson", "badjson::Thing"))
        .await
        .unwrap();
    assert!(out1.contains("from 1.0.0"), "{out1}");
    assert_eq!(
        reg.take_requests(),
        vec!["/ba/dj/badjson", "/crate/badjson/1.1.0/json"]
    );

    let s2 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    assert_eq!(
        s2.lookup_item(get_item_params("badjson", "badjson::Thing"))
            .await
            .unwrap(),
        out1
    );
    assert!(reg.take_requests().is_empty());

    // `cache_crate` with `latest` also falls back to cached 1.0.0 and backs off.
    let s3 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, Duration::ZERO);
    let cc1 = call_tool(
        s3,
        "cache_crate",
        r#"{"source":{"type":"registry","crate":"badjson","version":"latest"}}"#,
    )
    .await
    .unwrap();
    assert!(cc1.contains("Already cached: badjson 1.0.0"), "{cc1}");
    assert_eq!(reg.take_requests(), vec!["/crate/badjson/1.1.0/json"]);

    let s4 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let cc2 = call_tool(
        s4,
        "cache_crate",
        r#"{"source":{"type":"registry","crate":"badjson","version":"latest"}}"#,
    )
    .await
    .unwrap();
    assert!(cc2.contains("Already cached: badjson 1.0.0"), "{cc2}");
    assert!(reg.take_requests().is_empty());
}

#[tokio::test]
async fn stored_index_miss_refetches_once_for_newly_published_range_and_hop() {
    let reg = TestRegistry::start();
    let dir = TempDir::new().unwrap();
    let long_ttl = Duration::from_secs(300);
    let cache = DocsCache::new(dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);

    // 1. Fresh stored index lacks 1.0.105; reading `>=1.0.105` refetches once and answers 1.0.105.
    let anyhow: CrateName = "anyhow".parse().unwrap();
    write_atomic(
        &cache.crate_json_path(&anyhow, &CrateVersion::new("1.0.99".parse().unwrap())),
        &minimal_crate_json("anyhow", "from 1.0.99"),
    )
    .unwrap();
    write_atomic(
        &dir.path().join("crates/anyhow/index"),
        index_entry("anyhow", "1.0.99", false, "").as_bytes(),
    )
    .unwrap();
    reg.set_index(
        "anyhow",
        Ok(format!(
            "{}\n{}",
            index_entry("anyhow", "1.0.99", false, ""),
            index_entry("anyhow", "1.0.105", false, ""),
        )),
    );
    reg.set_docs(
        "anyhow",
        "1.0.105",
        Ok(minimal_crate_json("anyhow", "from 1.0.105")),
    );

    let s1 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let mut range = get_item_params("anyhow", "anyhow::Thing");
    range.version = Some(">=1.0.105".to_owned());
    let moved = s1.lookup_item(range.clone()).await.unwrap();
    assert!(moved.contains("from 1.0.105"), "{moved}");
    assert_eq!(
        reg.take_requests(),
        vec!["/an/yh/anyhow", "/crate/anyhow/1.0.105/json"]
    );

    // Subsequent read uses the newly stored body with 0 requests; truly missing range fetches once.
    let s2 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    assert_eq!(s2.lookup_item(range).await.unwrap(), moved);
    assert!(reg.take_requests().is_empty());

    let mut missing = get_item_params("anyhow", "anyhow::Thing");
    missing.version = Some(">=9.0.0".to_owned());
    assert!(s2.lookup_item(missing).await.is_err());
    assert_eq!(reg.take_requests(), vec!["/an/yh/anyhow"]);

    // 2. Re-export hop requiring a newly published dep version refetches dep's stored index once.
    let dep: CrateName = "dep_new".parse().unwrap();
    let host: CrateName = "host_hop".parse().unwrap();
    let v1 = CrateVersion::new("1.0.0".parse().unwrap());
    write_atomic(
        &cache.crate_json_path(&dep, &v1),
        &minimal_crate_json("dep_new", "from dep 1.0.0"),
    )
    .unwrap();
    write_atomic(
        &dir.path().join("crates/dep_new/index"),
        index_entry("dep_new", "1.0.0", false, "").as_bytes(),
    )
    .unwrap();
    reg.set_index(
        "dep_new",
        Ok(format!(
            "{}\n{}",
            index_entry("dep_new", "1.0.0", false, ""),
            index_entry("dep_new", "1.2.0", false, ""),
        )),
    );
    reg.set_docs(
        "dep_new",
        "1.2.0",
        Ok(minimal_crate_json("dep_new", "from dep 1.2.0")),
    );

    let host_json = br#"{
        "root": 0,
        "format_version": 53,
        "index": {
            "0": { "id": 0, "crate_id": 0, "name": "host_hop", "visibility": "public", "inner": { "module": { "is_crate": true, "items": [1] } } },
            "1": { "id": 1, "crate_id": 0, "name": null, "visibility": "public", "inner": { "use": { "source": "dep_new::Thing", "name": "Thing", "id": 90, "is_glob": false } } }
        },
        "paths": {
            "0": { "crate_id": 0, "path": ["host_hop"], "kind": "module" },
            "90": { "crate_id": 1, "path": ["dep_new", "Thing"], "kind": "struct" }
        }
    }"#;
    let host_line = index_entry(
        "host_hop",
        "1.0.0",
        false,
        r#"{"name":"dep_new","req":">=1.2.0","kind":"normal"}"#,
    );
    write_atomic(&cache.crate_json_path(&host, &v1), host_json).unwrap();
    write_atomic(
        &dir.path().join("crates/host_hop/index"),
        host_line.as_bytes(),
    )
    .unwrap();
    write_atomic(
        &cache
            .slot_dir(&CacheSlot::registry(host.clone(), v1))
            .join("deps.json"),
        host_line.as_bytes(),
    )
    .unwrap();

    let s3 = reg.server(dir.path(), INDEX_CHECK_INTERVAL, long_ttl);
    let hop = s3
        .lookup_item(get_item_params("host_hop", "host_hop::Thing"))
        .await
        .unwrap();
    assert!(hop.contains("from dep 1.2.0"), "{hop}");
    assert_eq!(
        reg.take_requests(),
        vec!["/de/p_/dep_new", "/crate/dep_new/1.2.0/json"]
    );
}
