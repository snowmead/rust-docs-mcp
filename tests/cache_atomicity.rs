//! Cache atomicity, per-crate lock deduplication, and in-memory LRU tests.

use rust_docs_mcp::cache::{CacheError, CacheSlot, DocsCache, write_atomic};
use rust_docs_mcp::domain::{CrateName, CrateVersion, VersionSpec};
use std::fs;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use tempfile::TempDir;

const ITOA_V61: &[u8] = include_bytes!("fixtures/itoa-1.0.19-v61.json.zst");
const SEMVER_V53: &[u8] = include_bytes!("fixtures/semver-1.0.26-v53.json.zst");
const SEMVER_V61: &[u8] = include_bytes!("fixtures/semver-1.0.28-v61.json.zst");

#[test]
fn write_atomic_never_exposes_partial_contents_or_leaks_temp_files() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("nested").join("docs.json");

    let payload_a = "A".repeat(64 * 1024);
    let payload_b = "B".repeat(64 * 1024);
    write_atomic(&target, payload_a.as_bytes()).unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let reader_done = Arc::clone(&done);
    let reader_target = target.clone();
    let expected_a = payload_a.clone();
    let expected_b = payload_b.clone();

    let reader = thread::spawn(move || {
        while !reader_done.load(Ordering::Relaxed) {
            let bytes = fs::read(&reader_target).expect("target file must always exist");
            let text = String::from_utf8(bytes).unwrap();
            assert!(
                text == expected_a || text == expected_b,
                "observed torn write of length {}",
                text.len()
            );
        }
    });

    for round in 0..40 {
        let body = if round % 2 == 0 {
            payload_b.as_bytes()
        } else {
            payload_a.as_bytes()
        };
        write_atomic(&target, body).unwrap();
    }
    done.store(true, Ordering::Relaxed);
    reader.join().unwrap();

    // Verify no sibling temp files remain.
    let entries: Vec<String> = fs::read_dir(target.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["docs.json".to_owned()]);
}

#[tokio::test]
async fn per_crate_lock_deduplicates_concurrent_fetches_and_persists_to_disk() {
    let dir = TempDir::new().unwrap();
    let cache = Arc::new(DocsCache::new(dir.path().to_path_buf(), NonZeroUsize::MIN));
    let name: CrateName = "itoa".parse().unwrap();
    let version = CrateVersion::new("1.0.19".parse().unwrap());
    let fetch_count = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..6 {
        let cache = Arc::clone(&cache);
        let name = name.clone();
        let version = version.clone();
        let fetch_count = Arc::clone(&fetch_count);
        handles.push(tokio::spawn(async move {
            cache
                .get_or_load::<CacheError, _, _>(&name, &version, || async move {
                    fetch_count.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    Ok(ITOA_V61.to_vec())
                })
                .await
        }));
    }

    for handle in handles {
        let krate = handle.await.unwrap().unwrap();
        assert_eq!(krate.format_version, 61);
    }
    assert_eq!(fetch_count.load(Ordering::SeqCst), 1);
    assert!(cache.crate_json_path(&name, &version).is_file());

    // Evict `itoa` from the 1-slot LRU by loading `semver`, then confirm `itoa`
    // reloads from disk without calling `fetch`.
    let semver_name: CrateName = "semver".parse().unwrap();
    let semver_ver = CrateVersion::new("1.0.28".parse().unwrap());
    cache
        .get_or_load::<CacheError, _, _>(&semver_name, &semver_ver, || async {
            Ok(SEMVER_V61.to_vec())
        })
        .await
        .unwrap();

    let reloaded = cache
        .get_or_load::<CacheError, _, _>(&name, &version, || async {
            panic!("should have hit on-disk cache after LRU eviction");
        })
        .await
        .unwrap();
    assert_eq!(reloaded.format_version, 61);
}

#[tokio::test]
async fn corrupt_cached_json_is_treated_as_miss_and_refetched() {
    let dir = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), NonZeroUsize::MIN);
    let name: CrateName = "itoa".parse().unwrap();
    let version = CrateVersion::new("1.0.19".parse().unwrap());

    write_atomic(&cache.crate_json_path(&name, &version), b"{corrupt json").unwrap();

    let fetched = Arc::new(AtomicUsize::new(0));
    let fetched_clone = Arc::clone(&fetched);
    let krate = cache
        .get_or_load::<CacheError, _, _>(&name, &version, || async move {
            fetched_clone.fetch_add(1, Ordering::SeqCst);
            Ok(ITOA_V61.to_vec())
        })
        .await
        .unwrap();
    assert_eq!(krate.format_version, 61);
    assert_eq!(fetched.load(Ordering::SeqCst), 1);

    // Repaired file on disk should now load without fetching again.
    let fresh_cache = DocsCache::new(dir.path().to_path_buf(), NonZeroUsize::MIN);
    let repaired = fresh_cache
        .get_or_load::<CacheError, _, _>(&name, &version, || async {
            panic!("repaired cache file should load without refetching");
        })
        .await
        .unwrap();
    assert_eq!(repaired.format_version, 61);
}

#[tokio::test]
async fn resolve_version_prefers_highest_matching_cached_version_offline() {
    let dir = TempDir::new().unwrap();
    let cache = DocsCache::new(dir.path().to_path_buf(), NonZeroUsize::MIN);
    let name: CrateName = "semver".parse().unwrap();
    let v26 = CrateVersion::new("1.0.26".parse().unwrap());
    let v28 = CrateVersion::new("1.0.28".parse().unwrap());

    cache
        .get_or_load::<CacheError, _, _>(&name, &v26, || async { Ok(SEMVER_V53.to_vec()) })
        .await
        .unwrap();
    cache
        .get_or_load::<CacheError, _, _>(&name, &v28, || async { Ok(SEMVER_V61.to_vec()) })
        .await
        .unwrap();

    // A newer version cached only as a feature variant has no automatic docs for
    // `cache_crate`, so `latest` must not pick it. An exact request for it needs no lookup.
    let v29 = CrateVersion::new("1.0.29".parse().unwrap());
    write_atomic(
        &cache.slot_variant_json_path(
            &CacheSlot::registry(name.clone(), v29.clone()),
            None,
            Some("feature-only"),
        ),
        SEMVER_V61,
    )
    .unwrap();

    let latest = cache
        .resolve_crate::<CacheError, _, _>(&name, &VersionSpec::Latest, || async {
            panic!("should resolve latest from cache without network");
        })
        .await
        .unwrap();
    assert_eq!(latest.version, v28);
    let exact = cache
        .resolve_crate::<CacheError, _, _>(
            &name,
            &VersionSpec::Exact(v29.as_semver().clone()),
            || async {
                panic!("should resolve an exact cached version without network");
            },
        )
        .await
        .unwrap();
    assert_eq!(exact.version, v29);

    let req: VersionSpec = "<1.0.28".parse().unwrap();
    let bounded = cache
        .resolve_crate::<CacheError, _, _>(&name, &req, || async {
            panic!("should resolve semver req from cache without network");
        })
        .await
        .unwrap();
    assert_eq!(bounded.version, v26);
}
