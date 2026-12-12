//! Offline integration tests for `Source { Registry, Git, Path }`, safe `.crate`
//! extraction, Cargo registry in-place lookup, feature variants, workspace members,
//! `cache_crate` (progress, cancellation, conditional MCP Tasks), `remove_crate`,
//! and `cache_status`, plus `#[ignore]` live network checks.

mod common;

use common::fixtures::get_item_params;
use common::mock_http;
use common::stdio::{read_json_line, send_json};
use flate2::Compression;
use flate2::write::GzEncoder;
use rust_docs_mcp::cache::{DEFAULT_LRU_CAPACITY, DocsCache};
use rust_docs_mcp::cache_tools::{
    CacheCrateParams, CacheStatusParams, RemoveCrateParams, SourceParam, cache_status,
    cache_task_options, parse_cache_request, remove_crate,
};
use rust_docs_mcp::docs_rs::DocsRsClient;
use rust_docs_mcp::domain::{CrateName, CrateVersion, VersionSpec};
use rust_docs_mcp::rustdoc;
use rust_docs_mcp::sources::{
    self, FeatureOptions, GitUrl, LOAD_DEADLINE, LoadOptions, Source, SourceLoadError,
    SourceOrigin, extract_crate_tar_gz, find_cargo_registry_source_in,
};
use serde_json::{Value, json};
use std::fs;
use std::io::BufReader;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tar::{Builder, EntryType, Header};
use tempfile::TempDir;

fn build_tar_gz(write_entries: impl FnOnce(&mut Builder<GzEncoder<Vec<u8>>>)) -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = Builder::new(encoder);
    write_entries(&mut builder);
    let encoder = builder.into_inner().unwrap();
    encoder.finish().unwrap()
}

fn append_file(builder: &mut Builder<GzEncoder<Vec<u8>>>, path: &str, data: &[u8], mode: u32) {
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_size(data.len() as u64);
    header.set_mode(mode);
    header.set_cksum();
    builder.append_data(&mut header, path, data).unwrap();
}

fn write_feature_fixture(root: &Path, name: &str) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!(
            r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2024"

[features]
default = ["default_feat"]
default_feat = []
axum = []
actix = []
"#
        ),
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"
#[cfg(all(feature = "axum", feature = "actix"))]
compile_error!("axum and actix are mutually exclusive");

#[cfg(feature = "default_feat")]
pub fn default_handler() {}

#[cfg(feature = "axum")]
pub fn axum_handler() {}

#[cfg(feature = "actix")]
pub fn actix_handler() {}
"#,
    )
    .unwrap();
}

fn write_workspace_fixture(root: &Path) {
    fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/alpha", "crates/beta", "crates/cli"]
resolver = "2"
"#,
    )
    .unwrap();
    for (dir, name, is_lib) in [
        ("crates/alpha", "ws-alpha", true),
        ("crates/beta", "ws-beta", true),
        ("crates/cli", "ws-cli", false),
    ] {
        let p = root.join(dir);
        fs::create_dir_all(p.join("src")).unwrap();
        fs::write(
            p.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.2.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        if is_lib {
            fs::write(
                p.join("src/lib.rs"),
                format!("pub fn {}_fn() {{}}\n", name.replace('-', "_")),
            )
            .unwrap();
        } else {
            fs::write(p.join("src/main.rs"), "fn main() {}\n").unwrap();
        }
    }
}

fn write_slow_build_fixture(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"slow-cancel\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        root.join("build.rs"),
        "fn main() { std::thread::sleep(std::time::Duration::from_secs(15)); }\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn never_reached() {}\n").unwrap();
}

#[test]
fn tar_extraction_accepts_valid_crate_and_strips_permissions() {
    let dir = TempDir::new().unwrap();
    let archive = build_tar_gz(|b| {
        append_file(
            b,
            "demo-0.1.0/Cargo.toml",
            b"[package]\nname=\"demo\"\n",
            0o644,
        );
        append_file(b, "demo-0.1.0/src/lib.rs", b"pub fn ok() {}\n", 0o4777);
    });
    let dest = dir.path().join("source");
    extract_crate_tar_gz(&archive, &dest, 1024 * 1024).unwrap();

    assert_eq!(
        fs::read_to_string(dest.join("src/lib.rs")).unwrap(),
        "pub fn ok() {}\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(dest.join("src/lib.rs"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o4000, 0, "setuid bit must not be preserved");
    }
    let siblings: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(siblings, vec!["source"]);
}

#[test]
fn tar_extraction_rejects_symlinks_traversal_and_multi_root() {
    // 1. Symlink entry.
    let symlink_archive = build_tar_gz(|b| {
        append_file(b, "demo-0.1.0/Cargo.toml", b"ok", 0o644);
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Symlink);
        h.set_size(0);
        h.set_cksum();
        b.append_link(&mut h, "demo-0.1.0/evil", "/etc/passwd")
            .unwrap();
    });
    let dir = TempDir::new().unwrap();
    let dest = dir.path().join("out");
    let err = extract_crate_tar_gz(&symlink_archive, &dest, 1024 * 1024).unwrap_err();
    assert!(matches!(
        err,
        SourceLoadError::UnsafeArchive { path: _, reason: _ }
    ));
    assert!(
        !dest.exists(),
        "failed extraction must not publish destination"
    );

    // 2. Hardlink entry.
    let hardlink_archive = build_tar_gz(|b| {
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Link);
        h.set_size(0);
        h.set_cksum();
        b.append_link(&mut h, "demo-0.1.0/hard", "demo-0.1.0/Cargo.toml")
            .unwrap();
    });
    let err = extract_crate_tar_gz(&hardlink_archive, &dest, 1024 * 1024).unwrap_err();
    assert!(matches!(
        err,
        SourceLoadError::UnsafeArchive { path: _, reason: _ }
    ));

    // 3. ParentDir traversal (`..`) written via raw header bytes.
    let traversal_archive = build_tar_gz(|b| {
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Regular);
        h.set_size(3);
        let raw_path = b"demo-0.1.0/../../escape.txt";
        h.as_gnu_mut().unwrap().name[..raw_path.len()].copy_from_slice(raw_path);
        h.set_cksum();
        b.append(&h, &b"bad"[..]).unwrap();
    });
    let err = extract_crate_tar_gz(&traversal_archive, &dest, 1024 * 1024).unwrap_err();
    assert!(matches!(
        err,
        SourceLoadError::UnsafeArchive { path: _, reason: _ }
    ));

    // 4. Multiple top-level directories.
    let multi_root = build_tar_gz(|b| {
        append_file(b, "demo-0.1.0/Cargo.toml", b"a", 0o644);
        append_file(b, "other-0.1.0/evil.rs", b"b", 0o644);
    });
    let err = extract_crate_tar_gz(&multi_root, &dest, 1024 * 1024).unwrap_err();
    assert!(matches!(
        err,
        SourceLoadError::UnsafeArchive { path: _, reason: _ }
    ));
    assert!(!dest.exists());
}

#[test]
fn tar_extraction_enforces_size_cap_atomically() {
    let dir = TempDir::new().unwrap();
    let payload = vec![b'x'; 2048];
    let archive = build_tar_gz(|b| {
        append_file(b, "demo-0.1.0/big.txt", &payload, 0o644);
    });
    let dest = dir.path().join("source");
    let err = extract_crate_tar_gz(&archive, &dest, 1024).unwrap_err();
    assert!(matches!(err, SourceLoadError::ArchiveTooLarge(1024)));
    assert!(!dest.exists());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

    // Byte cap enforced cumulatively across several files.
    let multi_file = build_tar_gz(|b| {
        append_file(b, "demo-0.1.0/a.txt", &[b'a'; 400], 0o644);
        append_file(b, "demo-0.1.0/b.txt", &[b'b'; 400], 0o644);
        append_file(b, "demo-0.1.0/c.txt", &[b'c'; 400], 0o644);
    });
    let err = extract_crate_tar_gz(&multi_file, &dest, 1000).unwrap_err();
    assert!(matches!(err, SourceLoadError::ArchiveTooLarge(1000)));
    assert!(!dest.exists());
}

#[test]
fn tar_extraction_rejects_abs_dot_longname_special_entries_and_replaces_dest() {
    let dir = TempDir::new().unwrap();
    let dest = dir.path().join("out");

    // 1. Absolute path written directly into raw header bytes.
    let abs_archive = build_tar_gz(|b| {
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Regular);
        h.set_size(2);
        let p = b"/demo-0.1.0/Cargo.toml";
        h.as_gnu_mut().unwrap().name[..p.len()].copy_from_slice(p);
        h.set_cksum();
        b.append(&h, &b"ok"[..]).unwrap();
    });
    assert!(matches!(
        extract_crate_tar_gz(&abs_archive, &dest, 1024 * 1024),
        Err(SourceLoadError::UnsafeArchive { path: _, reason: _ })
    ));

    // 2. Path starting with `./`.
    let dot_archive = build_tar_gz(|b| {
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Regular);
        h.set_size(2);
        let p = b"./demo-0.1.0/Cargo.toml";
        h.as_gnu_mut().unwrap().name[..p.len()].copy_from_slice(p);
        h.set_cksum();
        b.append(&h, &b"ok"[..]).unwrap();
    });
    assert!(matches!(
        extract_crate_tar_gz(&dot_archive, &dest, 1024 * 1024),
        Err(SourceLoadError::UnsafeArchive { path: _, reason: _ })
    ));

    // 3. GNU long name containing `..`.
    let gnu_long_traversal = build_tar_gz(|b| {
        let long_path = format!("demo-0.1.0/{}/../../escape.rs\0", "a".repeat(120));
        let mut lh = Header::new_gnu();
        lh.set_entry_type(EntryType::GNULongName);
        lh.set_size(long_path.len() as u64);
        lh.set_cksum();
        b.append_data(&mut lh, "././@LongLink", long_path.as_bytes())
            .unwrap();
        let mut fh = Header::new_gnu();
        fh.set_entry_type(EntryType::Regular);
        fh.set_size(2);
        fh.set_cksum();
        b.append_data(&mut fh, "placeholder", &b"no"[..]).unwrap();
    });
    assert!(matches!(
        extract_crate_tar_gz(&gnu_long_traversal, &dest, 1024 * 1024),
        Err(SourceLoadError::UnsafeArchive { path: _, reason: _ })
    ));

    // 4. PAX extended header long path containing `..`.
    let pax_long_traversal = build_tar_gz(|b| {
        let target = format!("demo-0.1.0/{}/../../escape.rs", "b".repeat(120));
        let rec_body = format!(" path={target}\n");
        let mut total = rec_body.len() + 3;
        while format!("{total}{rec_body}").len() != total {
            total = format!("{total}{rec_body}").len();
        }
        let pax_record = format!("{total}{rec_body}");
        let mut xh = Header::new_ustar();
        xh.set_entry_type(EntryType::XHeader);
        xh.set_size(pax_record.len() as u64);
        xh.set_cksum();
        b.append_data(&mut xh, "PaxHeaders/escape", pax_record.as_bytes())
            .unwrap();
        let mut fh = Header::new_ustar();
        fh.set_entry_type(EntryType::Regular);
        fh.set_size(2);
        fh.set_cksum();
        b.append_data(&mut fh, "demo-0.1.0/placeholder", &b"no"[..])
            .unwrap();
    });
    assert!(matches!(
        extract_crate_tar_gz(&pax_long_traversal, &dest, 1024 * 1024),
        Err(SourceLoadError::UnsafeArchive { path: _, reason: _ })
    ));

    // 5. Char device, block device, FIFO, and PAX global header entries.
    for kind in [
        EntryType::Char,
        EntryType::Block,
        EntryType::Fifo,
        EntryType::XGlobalHeader,
    ] {
        let special = build_tar_gz(|b| {
            let mut h = Header::new_ustar();
            h.set_entry_type(kind);
            h.set_size(0);
            h.set_cksum();
            b.append_data(&mut h, "demo-0.1.0/special", &[][..])
                .unwrap();
        });
        assert!(
            matches!(
                extract_crate_tar_gz(&special, &dest, 1024 * 1024),
                Err(SourceLoadError::UnsafeArchive { path: _, reason: _ })
            ),
            "expected rejection for entry type {kind:?}"
        );
    }
    assert!(!dest.exists());

    // 6. Replacing an existing destination swaps cleanly with no leftover files or temp dirs.
    let v1 = build_tar_gz(|b| {
        append_file(b, "demo-0.1.0/old.rs", b"old", 0o644);
    });
    let v2 = build_tar_gz(|b| {
        append_file(b, "demo-0.1.0/new.rs", b"new", 0o644);
    });
    extract_crate_tar_gz(&v1, &dest, 1024 * 1024).unwrap();
    assert!(dest.join("old.rs").is_file());
    extract_crate_tar_gz(&v2, &dest, 1024 * 1024).unwrap();
    assert!(!dest.join("old.rs").exists());
    assert_eq!(fs::read_to_string(dest.join("new.rs")).unwrap(), "new");
    let siblings: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(siblings, vec!["out"]);
}

#[tokio::test]
async fn remove_crate_rejects_traversal_and_unlinks_symlink_without_following() {
    let cache_dir = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);

    for (name, version) in [("../x", None), ("a/b", None), ("demo", Some("1.0.0/../.."))] {
        let res = remove_crate(
            &cache,
            RemoveCrateParams {
                crate_name: name.into(),
                version: version.map(str::to_owned),
            },
        )
        .await;
        assert!(
            res.is_err(),
            "expected rejection for crate=`{name}` version=`{version:?}`"
        );
    }

    #[cfg(unix)]
    {
        let victim = TempDir::new().unwrap();
        let victim_file = victim.path().join("keep.txt");
        fs::write(&victim_file, "important").unwrap();

        let crates_dir = cache_dir.path().join("crates");
        fs::create_dir_all(&crates_dir).unwrap();
        let link = crates_dir.join("linked-crate");
        std::os::unix::fs::symlink(victim.path(), &link).unwrap();

        let out = remove_crate(
            &cache,
            RemoveCrateParams {
                crate_name: "linked-crate".into(),
                version: None,
            },
        )
        .await
        .unwrap();
        assert!(out.starts_with("Removed linked-crate"), "got: {out}");
        assert!(
            fs::symlink_metadata(&link).is_err(),
            "symlink must be removed"
        );
        assert_eq!(
            fs::read_to_string(&victim_file).unwrap(),
            "important",
            "symlink target contents must remain intact"
        );
    }
}

#[test]
fn cargo_registry_lookup_finds_crate_in_place() {
    let cargo_home = TempDir::new().unwrap();
    // Non-crates.io registry directories must be ignored (L4).
    let third_party = cargo_home
        .path()
        .join("registry/src/custom.example.com-deadbeef/demo-0.1.0");
    fs::create_dir_all(&third_party).unwrap();
    fs::write(third_party.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();

    let name: CrateName = "demo".parse().unwrap();
    let ver = CrateVersion::new("0.1.0".parse().unwrap());
    assert!(
        find_cargo_registry_source_in(cargo_home.path(), &name, &ver).is_none(),
        "third-party registry folder must not be used for crates.io lookups"
    );

    let crate_dir = cargo_home
        .path()
        .join("registry/src/index.crates.io-6f17d22bba15001f/demo-0.1.0");
    fs::create_dir_all(&crate_dir).unwrap();
    fs::write(crate_dir.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();

    assert_eq!(
        find_cargo_registry_source_in(cargo_home.path(), &name, &ver).as_deref(),
        Some(crate_dir.as_path())
    );
    let missing = CrateVersion::new("9.9.9".parse().unwrap());
    assert!(find_cargo_registry_source_in(cargo_home.path(), &name, &missing).is_none());
}

#[tokio::test]
async fn path_source_auto_feature_fallback_and_separate_variants_and_status() {
    let src_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    write_feature_fixture(src_dir.path(), "feat-demo");

    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let docs_rs = DocsRsClient::new().unwrap();
    let source = Source::Path {
        path: src_dir.path().to_path_buf(),
        name: None,
    };

    // 1. Auto fallback: `--all-features` fails due to compile_error!, falls back to default.
    let auto_loaded = sources::load(&cache, &docs_rs, &source, &LoadOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(auto_loaded.crate_name.as_str(), "feat-demo");
    assert_eq!(auto_loaded.version.to_string(), "0.1.0");
    assert!(!auto_loaded.from_cache);
    assert_eq!(
        auto_loaded.entries[0].effective_features,
        FeatureOptions::Selected {
            features: Vec::new(),
            no_default_features: false,
        }
    );
    let auto_crate =
        rustdoc::parse_bytes(&fs::read(&auto_loaded.entries[0].json_path).unwrap()).unwrap();
    let auto_names: Vec<_> = auto_crate
        .index
        .values()
        .filter_map(|i| i.name.as_deref())
        .collect();
    assert!(auto_names.contains(&"default_handler"));
    assert!(!auto_names.contains(&"axum_handler"));

    // 2. Explicit `axum` and `actix` variants stay separate in cache.
    let axum_opts = LoadOptions {
        features: FeatureOptions::new(Some(vec!["axum".into()]), None, None).unwrap(),
        members: None,
        force: false,
        deadline: None,
    };
    let axum_loaded = sources::load(&cache, &docs_rs, &source, &axum_opts, None)
        .await
        .unwrap();
    let axum_crate =
        rustdoc::parse_bytes(&fs::read(&axum_loaded.entries[0].json_path).unwrap()).unwrap();
    let axum_names: Vec<_> = axum_crate
        .index
        .values()
        .filter_map(|i| i.name.as_deref())
        .collect();
    assert!(axum_names.contains(&"axum_handler"));
    assert!(!axum_names.contains(&"default_handler"));

    let actix_opts = LoadOptions {
        features: FeatureOptions::new(Some(vec!["actix".into()]), None, None).unwrap(),
        members: None,
        force: false,
        deadline: None,
    };
    let actix_loaded = sources::load(&cache, &docs_rs, &source, &actix_opts, None)
        .await
        .unwrap();
    assert_ne!(
        axum_loaded.entries[0].json_path,
        actix_loaded.entries[0].json_path
    );

    // Warm hit reuses cache without rebuilding.
    let warm = sources::load(&cache, &docs_rs, &source, &axum_opts, None)
        .await
        .unwrap();
    assert!(warm.from_cache);

    // 3. `cache_status` reports all 3 variants + filter works.
    let status = cache_status(&cache, CacheStatusParams { crates: None })
        .await
        .unwrap()
        .to_compact_text();
    assert!(status.contains("feat-demo 0.1.0"), "got:\n{status}");
    assert!(
        status.contains("auto (effective: default)"),
        "got:\n{status}"
    );
    assert!(status.contains("variant `axum`"), "got:\n{status}");
    assert!(status.contains("variant `actix`"), "got:\n{status}");

    let filtered = cache_status(
        &cache,
        CacheStatusParams {
            crates: Some(vec!["other".into()]),
        },
    )
    .await
    .unwrap()
    .to_compact_text();
    assert_eq!(filtered, "Cache is empty.");

    // 4. `remove_crate` deletes and is idempotent.
    let removed = remove_crate(
        &cache,
        RemoveCrateParams {
            crate_name: "feat-demo".into(),
            version: Some("0.1.0".into()),
        },
    )
    .await
    .unwrap();
    assert!(removed.starts_with("Removed feat-demo 0.1.0"));
    let again = remove_crate(
        &cache,
        RemoveCrateParams {
            crate_name: "feat-demo".into(),
            version: Some("0.1.0".into()),
        },
    )
    .await
    .unwrap();
    assert!(again.starts_with("Not cached:"));
}

#[tokio::test]
async fn path_workspace_caches_members_and_reports_unknown_member() {
    let ws_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    write_workspace_fixture(ws_dir.path());

    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let docs_rs = DocsRsClient::new().unwrap();
    let source = Source::Path {
        path: ws_dir.path().to_path_buf(),
        name: Some("my-ws".parse().unwrap()),
    };

    // Unknown member error lists available members.
    let err = sources::load(
        &cache,
        &docs_rs,
        &source,
        &LoadOptions {
            features: FeatureOptions::Auto,
            members: Some(vec!["nope".into()]),
            force: false,
            deadline: None,
        },
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("ws-alpha"), "got: {err}");
    assert!(err.to_string().contains("ws-beta"), "got: {err}");

    // Cache one member by relative directory path.
    let one = sources::load(
        &cache,
        &docs_rs,
        &source,
        &LoadOptions {
            features: FeatureOptions::Auto,
            members: Some(vec!["crates/alpha".into()]),
            force: false,
            deadline: None,
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(one.entries.len(), 1);
    assert_eq!(one.entries[0].member.as_deref(), Some("ws-alpha"));

    // Cache all library members (skips binary-only `ws-cli`, reuses `ws-alpha`).
    let all = sources::load(&cache, &docs_rs, &source, &LoadOptions::default(), None)
        .await
        .unwrap();
    let members: Vec<_> = all
        .entries
        .iter()
        .filter_map(|e| e.member.as_deref())
        .collect();
    assert_eq!(members, vec!["ws-alpha", "ws-beta"]);

    let status = cache_status(&cache, CacheStatusParams { crates: None })
        .await
        .unwrap()
        .to_compact_text();
    assert!(status.contains("member `ws-alpha`"), "got:\n{status}");
    assert!(status.contains("member `ws-beta`"), "got:\n{status}");
}

#[tokio::test]
async fn path_pointing_at_workspace_member_builds_only_that_member() {
    let ws_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    write_workspace_fixture(ws_dir.path());

    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let docs_rs = DocsRsClient::new().unwrap();

    let alpha = sources::load(
        &cache,
        &docs_rs,
        &Source::Path {
            path: ws_dir.path().join("crates/alpha"),
            name: None,
        },
        &LoadOptions::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(alpha.crate_name.as_str(), "ws-alpha");
    assert_eq!(alpha.entries.len(), 1);
    assert_eq!(alpha.entries[0].member, None);
    let krate = rustdoc::parse_bytes(&fs::read(&alpha.entries[0].json_path).unwrap()).unwrap();
    assert!(
        krate
            .index
            .values()
            .any(|i| i.name.as_deref() == Some("ws_alpha_fn"))
    );

    // Pointing at a binary-only member must fail with BinaryOnly instead of building siblings.
    let cli_err = sources::load(
        &cache,
        &docs_rs,
        &Source::Path {
            path: ws_dir.path().join("crates/cli"),
            name: None,
        },
        &LoadOptions::default(),
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(cli_err, SourceLoadError::BinaryOnly(_)));
}

#[cfg(unix)]
fn write_fake_ssh_script(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let script = dir.join("fake-ssh.sh");
    fs::write(
        &script,
        "#!/bin/sh\nwhile [ \"$#\" -gt 1 ]; do shift; done\nexec sh -c \"$1\"\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    script
}

#[cfg(unix)]
#[test]
fn git_source_clones_branch_and_tag_offline_and_builds_docs() {
    let repo_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    let helper_dir = TempDir::new().unwrap();
    let fake_ssh = write_fake_ssh_script(helper_dir.path());
    write_feature_fixture(repo_dir.path(), "git-demo");

    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .current_dir(repo_dir.path())
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["add", "."]);
    run(&["commit", "-m", "initial"]);
    run(&["tag", "v0.1.0"]);
    run(&["checkout", "-b", "dev"]);
    fs::write(
        repo_dir.path().join("src/lib.rs"),
        "pub fn dev_only_fn() {}\n",
    )
    .unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "dev branch"]);

    let url = format!("ssh://test@localhost{}", repo_dir.path().display());
    assert!(GitUrl::parse(&url).is_ok());

    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .env("GIT_SSH_COMMAND", &fake_ssh)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "git-test", "version": "1.0" }
            }
        }),
    );
    let _ = read_json_line(&mut stdout);
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "cache_crate",
                "arguments": {
                    "source": { "type": "git", "url": url, "branch": "dev" }
                }
            }
        }),
    );
    let dev_resp = read_json_line(&mut stdout);
    assert_ne!(dev_resp["result"]["isError"], true, "got: {dev_resp}");
    let dev_text = dev_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        dev_text.contains("git-demo 0.1.0+git."),
        "expected 0.1.0+git. version in:\n{dev_text}"
    );
    assert!(dev_text.contains("git (branch:dev @"), "got:\n{dev_text}");
    let dev_ver = dev_text
        .split_whitespace()
        .find(|w| w.starts_with("0.1.0+git."))
        .unwrap()
        .to_owned();

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "cache_crate",
                "arguments": {
                    "source": { "type": "git", "url": url, "tag": "v0.1.0" }
                }
            }
        }),
    );
    let tag_resp = read_json_line(&mut stdout);
    assert_ne!(tag_resp["result"]["isError"], true, "got: {tag_resp}");
    let tag_text = tag_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        tag_text.contains("git-demo 0.1.0+git."),
        "expected 0.1.0+git. version in:\n{tag_text}"
    );
    assert!(tag_text.contains("git (tag:v0.1.0 @"), "got:\n{tag_text}");
    let tag_ver = tag_text
        .split_whitespace()
        .find(|w| w.starts_with("0.1.0+git."))
        .unwrap()
        .to_owned();
    assert_ne!(dev_ver, tag_ver, "branch and tag commits must differ");

    drop(stdin);
    assert!(child.wait().unwrap().success());

    // Confirm both cloned versions produced distinct docs containing their respective functions.
    let mut found_dev = false;
    let mut found_tag = false;
    let mut stack = vec![cache_dir.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().and_then(|n| n.to_str()) == Some("docs.json") {
                let krate = rustdoc::parse_bytes(&fs::read(&p).unwrap()).unwrap();
                if krate
                    .index
                    .values()
                    .any(|i| i.name.as_deref() == Some("dev_only_fn"))
                {
                    found_dev = true;
                }
                if krate
                    .index
                    .values()
                    .any(|i| i.name.as_deref() == Some("default_handler"))
                {
                    found_tag = true;
                }
            }
        }
    }
    assert!(found_dev, "expected dev_only_fn in cached git branch docs");
    assert!(found_tag, "expected default_handler in cached git tag docs");
}

#[cfg(unix)]
#[test]
fn git_workspace_selects_member_by_relative_path() {
    let repo_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    let helper_dir = TempDir::new().unwrap();
    let fake_ssh = write_fake_ssh_script(helper_dir.path());
    write_workspace_fixture(repo_dir.path());

    for args in [
        &["init", "-b", "main"][..],
        &["add", "."],
        &["commit", "-m", "workspace"],
    ] {
        let out = Command::new("git")
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .current_dir(repo_dir.path())
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
    }

    let url = format!("ssh://test@localhost{}", repo_dir.path().display());
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .env("GIT_SSH_COMMAND", &fake_ssh)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "git-ws-test", "version": "1.0" }
            }
        }),
    );
    let _ = read_json_line(&mut stdout);
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "cache_crate",
                "arguments": {
                    "source": { "type": "git", "url": url },
                    "members": ["crates/alpha"]
                }
            }
        }),
    );
    let resp = read_json_line(&mut stdout);
    assert_ne!(resp["result"]["isError"], true, "got: {resp}");
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("ws-alpha"), "got:\n{text}");
    assert!(!text.contains("ws-beta"), "got:\n{text}");

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[cfg(unix)]
#[tokio::test]
async fn git_read_tool_picks_newest_branch_commit_and_matches_full_sha() {
    use rust_docs_mcp::cache::write_atomic;
    use rust_docs_mcp::mcp::McpServer;

    let repo_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    let helper_dir = TempDir::new().unwrap();
    let fake_ssh = write_fake_ssh_script(helper_dir.path());
    fs::create_dir_all(repo_dir.path().join("src")).unwrap();
    fs::write(
        repo_dir.path().join("Cargo.toml"),
        "[package]\nname = \"git-ref-demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        repo_dir.path().join("src/lib.rs"),
        "pub fn first_commit_fn() {}\n",
    )
    .unwrap();

    let run = |args: &[&str]| -> String {
        let out = Command::new("git")
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .current_dir(repo_dir.path())
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    run(&["init", "-b", "main"]);
    run(&["add", "."]);
    run(&["commit", "-m", "commit 1"]);
    let sha1 = run(&["rev-parse", "HEAD"]);
    assert_eq!(sha1.len(), 40);

    let url = format!("ssh://test@localhost{}", repo_dir.path().display());
    let cache_branch = |url: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
            .arg("--cache-dir")
            .arg(cache_dir.path())
            .env("GIT_SSH_COMMAND", &fake_ssh)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        send_json(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "git-ref-test", "version": "1.0" }
                }
            }),
        );
        let _ = read_json_line(&mut stdout);
        send_json(
            &mut stdin,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        );
        send_json(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "cache_crate",
                    "arguments": { "source": { "type": "git", "url": url, "branch": "main" } }
                }
            }),
        );
        let resp = read_json_line(&mut stdout);
        drop(stdin);
        assert!(child.wait().unwrap().success());
        resp
    };
    let cached_ok = |resp: Value| assert_ne!(resp["result"]["isError"], true, "got: {resp}");

    // Cache branch `main` at commit 1.
    cached_ok(cache_branch(&url));

    // Advance branch `main` to commit 2 and cache again.
    fs::write(
        repo_dir.path().join("src/lib.rs"),
        "pub fn second_commit_fn() {}\n",
    )
    .unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "commit 2"]);
    let sha2 = run(&["rev-parse", "HEAD"]);
    assert_ne!(sha1, sha2);
    cached_ok(cache_branch(&url));

    let server = McpServer::new(
        DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        DocsRsClient::new().unwrap(),
    );

    // Reading by branch `main` MUST resolve the newest commit (commit 2).
    let mut branch_p = get_item_params("git-ref-demo", "git_ref_demo::second_commit_fn");
    branch_p.source = Some(SourceParam::Git {
        url: url.clone(),
        branch: Some("main".into()),
        tag: None,
        rev: None,
        crate_name: None,
    });
    let branch_md = server.lookup_item(branch_p).await.unwrap();
    assert!(branch_md.contains("second_commit_fn"), "got:\n{branch_md}");

    // Reading by the full 40-char SHA of commit 1 MUST match the full commit it recorded.
    let mut rev_p = get_item_params("git-ref-demo", "git_ref_demo::first_commit_fn");
    rev_p.source = Some(SourceParam::Git {
        url: url.clone(),
        branch: None,
        tag: None,
        rev: Some(sha1),
        crate_name: None,
    });
    let rev_md = server.lookup_item(rev_p).await.unwrap();
    assert!(rev_md.contains("first_commit_fn"), "got:\n{rev_md}");

    // A different commit that shares commit 2's 12-character slot name must not reuse it.
    let url_dir = fs::read_dir(cache_dir.path().join("git"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let meta_path = url_dir.join(&sha2[..12]).join("source.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["origin"]["full_commit"], sha2.as_str());
    let other_commit = format!("{}{}", &sha2[..12], "0".repeat(28));
    meta["origin"]["full_commit"] = json!(other_commit);
    fs::write(&meta_path, meta.to_string()).unwrap();
    let collision = cache_branch(&url);
    assert_eq!(collision["result"]["isError"], true, "got: {collision}");
    let text = collision["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains(&sha2) && text.contains(&other_commit),
        "got: {text}"
    );

    // A slot that records no full commit may hold another commit's tree and docs: it starts
    // over from the fresh clone, and the full commit is recorded.
    meta["origin"]["full_commit"] = Value::Null;
    fs::write(&meta_path, meta.to_string()).unwrap();
    let lib_rs = url_dir.join(&sha2[..12]).join("source/src/lib.rs");
    fs::write(&lib_rs, "pub fn other_commit_fn() {}\n").unwrap();
    let other_docs = url_dir
        .join(&sha2[..12])
        .join("variants/other-commit/docs.json");
    write_atomic(&other_docs, b"{}").unwrap();
    cached_ok(cache_branch(&url));
    assert!(
        !other_docs.exists(),
        "docs from the old tree must not survive"
    );
    assert_eq!(
        fs::read_to_string(&lib_rs).unwrap(),
        "pub fn second_commit_fn() {}\n"
    );
    let meta: Value = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["origin"]["full_commit"], sha2.as_str());

    // A build that fails still records its commit, so a retry keeps what was built.
    fs::write(repo_dir.path().join("src/lib.rs"), "pub fn broken( {}\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "commit 3"]);
    let sha3 = run(&["rev-parse", "HEAD"]);
    let failed = cache_branch(&url);
    assert_eq!(failed["result"]["isError"], true, "got: {failed}");
    let meta_path = url_dir.join(&sha3[..12]).join("source.json");
    let meta: Value = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["origin"]["full_commit"], sha3.as_str());
}

#[test]
fn build_script_does_not_receive_git_token_env_vars() {
    let src_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    fs::create_dir_all(src_dir.path().join("src")).unwrap();
    fs::write(
        src_dir.path().join("Cargo.toml"),
        "[package]\nname = \"env-check\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        src_dir.path().join("build.rs"),
        r#"fn main() {
    assert!(std::env::var_os("GITHUB_TOKEN").is_none(), "GITHUB_TOKEN leaked to build.rs");
    assert!(std::env::var_os("GIT_TOKEN").is_none(), "GIT_TOKEN leaked to build.rs");
}
"#,
    )
    .unwrap();
    fs::write(src_dir.path().join("src/lib.rs"), "pub fn clean() {}\n").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .env("GITHUB_TOKEN", "ghp_secret_must_not_leak")
        .env("GIT_TOKEN", "git_secret_must_not_leak")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "env-test", "version": "1.0" }
            }
        }),
    );
    let _ = read_json_line(&mut stdout);
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "cache_crate",
                "arguments": {
                    "source": { "type": "path", "path": src_dir.path().to_str().unwrap() }
                }
            }
        }),
    );
    let resp = read_json_line(&mut stdout);
    assert_ne!(resp["result"]["isError"], true, "got: {resp}");
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[cfg(unix)]
#[tokio::test]
async fn namespaces_isolate_registry_git_and_path_and_refresh_on_edit() {
    use rust_docs_mcp::cache::write_atomic;
    use rust_docs_mcp::mcp::McpServer;
    use rust_docs_mcp::overview::{CrateOverviewParams, OverviewSection, crate_overview};

    let cache_dir = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let docs_rs = DocsRsClient::new().unwrap();

    // Seed registry `semver` 1.0.28 in `crates/`.
    let semver_name: CrateName = "semver".parse().unwrap();
    let semver_v28 = CrateVersion::new("1.0.28".parse().unwrap());
    let minimal = br#"{"root":0,"format_version":61,"index":{"0":{"id":0,"name":"semver","inner":{"module":{"items":[]}}}},"paths":{}}"#;
    write_atomic(&cache.crate_json_path(&semver_name, &semver_v28), minimal).unwrap();

    // Clone a git repo whose Cargo.toml claims name="semver", version="9.9.9".
    let repo_dir = TempDir::new().unwrap();
    let helper_dir = TempDir::new().unwrap();
    let fake_ssh = write_fake_ssh_script(helper_dir.path());
    fs::create_dir_all(repo_dir.path().join("src")).unwrap();
    fs::write(
        repo_dir.path().join("Cargo.toml"),
        "[package]\nname = \"semver\"\nversion = \"9.9.9\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        repo_dir.path().join("src/lib.rs"),
        "pub fn hijacked_from_git() {}\n",
    )
    .unwrap();
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .current_dir(repo_dir.path())
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@e")
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out);
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    let git_url = format!("ssh://test@localhost{}", repo_dir.path().display());
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .env("GIT_SSH_COMMAND", &fake_ssh)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "ns-test", "version": "1.0" }
            }
        }),
    );
    let _ = read_json_line(&mut stdout);
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "cache_crate",
                "arguments": { "source": { "type": "git", "url": git_url } }
            }
        }),
    );
    let resp = read_json_line(&mut stdout);
    assert_ne!(resp["result"]["isError"], true, "got: {resp}");
    drop(stdin);
    assert!(child.wait().unwrap().success());

    // Registry resolution MUST still return 1.0.28, never the git repo's 9.9.9!
    let resolved = cache
        .resolve_crate::<rust_docs_mcp::cache::CacheError, _, _>(
            &semver_name,
            &VersionSpec::Latest,
            || async { panic!("must resolve from registry cache") },
        )
        .await
        .unwrap();
    assert_eq!(resolved.version, semver_v28);
    assert!(cache_dir.path().join("git").is_dir());

    // Path crates live under `path/<canonical-path-hash>/` and same-named folders never collide.
    let parent_a = TempDir::new().unwrap();
    let parent_b = TempDir::new().unwrap();
    let dir_a = parent_a.path().join("same-name");
    let dir_b = parent_b.path().join("same-name");
    write_feature_fixture(&dir_a, "same-crate");
    write_feature_fixture(&dir_b, "same-crate");
    fs::write(dir_a.join("src/lib.rs"), "pub fn only_in_a() {}\n").unwrap();
    fs::write(dir_b.join("src/lib.rs"), "pub fn only_in_b() {}\n").unwrap();

    let src_a = Source::Path {
        path: dir_a.clone(),
        name: None,
    };
    let src_b = Source::Path {
        path: dir_b.clone(),
        name: None,
    };
    let loaded_a = sources::load(&cache, &docs_rs, &src_a, &LoadOptions::default(), None)
        .await
        .unwrap();
    let loaded_b = sources::load(&cache, &docs_rs, &src_b, &LoadOptions::default(), None)
        .await
        .unwrap();
    assert!(
        loaded_a.entries[0]
            .json_path
            .starts_with(cache_dir.path().join("path"))
    );
    assert_ne!(loaded_a.entries[0].json_path, loaded_b.entries[0].json_path);

    // Warm hit must NOT overwrite source.json.
    let meta_path = loaded_a.entries[0]
        .json_path
        .parent()
        .unwrap()
        .join("source.json");
    let sentinel = format!("{}\n", fs::read_to_string(&meta_path).unwrap());
    fs::write(&meta_path, &sentinel).unwrap();
    let warm_a = sources::load(&cache, &docs_rs, &src_a, &LoadOptions::default(), None)
        .await
        .unwrap();
    assert!(warm_a.from_cache);
    assert_eq!(
        fs::read_to_string(&meta_path).unwrap(),
        sentinel,
        "cache hit must not overwrite source.json"
    );

    // Read tool addresses the Path entry explicitly by source.
    let server = McpServer::new(
        DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        DocsRsClient::new().unwrap(),
    );
    let mut p_a = get_item_params("same-crate", "same_crate::only_in_a");
    p_a.source = Some(SourceParam::Path {
        path: dir_a.to_string_lossy().into_owned(),
        crate_name: None,
    });
    let md_a = server.lookup_item(p_a).await.unwrap();
    assert!(md_a.contains("only_in_a"));
    let features_a = || {
        crate_overview(
            &cache,
            &docs_rs,
            CrateOverviewParams {
                crate_name: "same-crate".into(),
                version: None,
                sections: Some(vec![OverviewSection::Features]),
                max_depth: None,
                focus: None,
                source: Some(SourceParam::Path {
                    path: dir_a.to_string_lossy().into_owned(),
                    crate_name: None,
                }),
                member: None,
                features: None,
                no_default_features: None,
                all_features: None,
            },
        )
    };
    let (before, _) = features_a().await.unwrap();
    assert!(!before.contains("new_feat"), "got:\n{before}");

    // Editing the Path crate, manifest included, triggers an automatic rebuild!
    fs::write(dir_a.join("src/lib.rs"), "pub fn edited_fn() {}\n").unwrap();
    let manifest = fs::read_to_string(dir_a.join("Cargo.toml")).unwrap();
    fs::write(
        dir_a.join("Cargo.toml"),
        manifest.replace("actix = []", "actix = []\nnew_feat = []"),
    )
    .unwrap();
    let rebuilt = sources::load(&cache, &docs_rs, &src_a, &LoadOptions::default(), None)
        .await
        .unwrap();
    assert!(!rebuilt.from_cache, "edited path crate must rebuild");
    let (after, _) = features_a().await.unwrap();
    assert!(after.contains("new_feat"), "got:\n{after}");
    let krate = rustdoc::parse_bytes(&fs::read(&rebuilt.entries[0].json_path).unwrap()).unwrap();
    assert!(
        krate
            .index
            .values()
            .any(|i| i.name.as_deref() == Some("edited_fn"))
    );
}

#[tokio::test]
async fn member_validation_rejects_traversal_and_absolute_paths() {
    use rust_docs_mcp::cache::{CacheError, CacheSlot};
    use rust_docs_mcp::mcp::McpServer;
    use rust_docs_mcp::overview::{CrateOverviewParams, crate_overview};

    let src_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    write_feature_fixture(src_dir.path(), "member-check");
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let docs_rs = DocsRsClient::new().unwrap();

    let source = Source::Path {
        path: src_dir.path().to_path_buf(),
        name: None,
    };
    sources::load(&cache, &docs_rs, &source, &LoadOptions::default(), None)
        .await
        .unwrap();

    let server = McpServer::new(
        DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        DocsRsClient::new().unwrap(),
    );
    let slot = CacheSlot::path(&fs::canonicalize(src_dir.path()).unwrap());

    for bad_member in ["..", "/etc/passwd", "a/b", ".", ""] {
        let slot_err = cache
            .get_or_load_slot::<CacheError, _, _>(&slot, Some(bad_member), None, false, || async {
                Ok(Vec::new())
            })
            .await
            .unwrap_err();
        assert!(
            matches!(
                slot_err,
                CacheError::InvalidPathSegment {
                    kind: "member",
                    value: _
                }
            ),
            "expected InvalidPathSegment for `{bad_member}`, got: {slot_err}"
        );

        let mut item_p = get_item_params("member-check", "default_handler");
        item_p.source = Some(SourceParam::Path {
            path: src_dir.path().to_string_lossy().into_owned(),
            crate_name: None,
        });
        item_p.member = Some(bad_member.into());
        let item_err = server.lookup_item(item_p).await.unwrap_err();
        assert!(
            item_err
                .to_string()
                .contains("single normal path component"),
            "get_item should reject member `{bad_member}`, got: {item_err}"
        );

        let ov_err = crate_overview(
            &cache,
            &docs_rs,
            CrateOverviewParams {
                crate_name: "member-check".into(),
                version: None,
                sections: None,
                max_depth: None,
                focus: None,
                source: Some(SourceParam::Path {
                    path: src_dir.path().to_string_lossy().into_owned(),
                    crate_name: None,
                }),
                member: Some(bad_member.into()),
                features: None,
                no_default_features: None,
                all_features: None,
            },
        )
        .await
        .unwrap_err();
        assert!(
            ov_err.contains("single normal path component"),
            "crate_overview should reject member `{bad_member}`, got: {ov_err}"
        );
    }
}

#[tokio::test]
async fn task_ttl_covers_load_deadline_and_load_enforces_deadline() {
    let opts = cache_task_options(LOAD_DEADLINE);
    let min_ms = u64::try_from(LOAD_DEADLINE.as_millis()).unwrap();
    assert!(
        opts.ttl_ms.is_some_and(|ttl| ttl >= min_ms),
        "task TTL {:?} must be at least LOAD_DEADLINE ({min_ms}ms)",
        opts.ttl_ms
    );

    let slow_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    write_slow_build_fixture(slow_dir.path());
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let docs_rs = DocsRsClient::new().unwrap();

    let start = Instant::now();
    let err = sources::load(
        &cache,
        &docs_rs,
        &Source::Path {
            path: slow_dir.path().to_path_buf(),
            name: None,
        },
        &LoadOptions {
            features: FeatureOptions::Auto,
            members: None,
            force: false,
            deadline: Some(Duration::from_millis(250)),
        },
        None,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("timed out"),
        "expected deadline timeout error, got: {err}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "load deadline did not fire promptly: {:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn concurrent_loads_and_force_serialize_under_single_flight_lock() {
    use std::sync::Arc;

    let src_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    write_feature_fixture(src_dir.path(), "race-demo");
    fs::write(
        src_dir.path().join("build.rs"),
        "fn main() { std::thread::sleep(std::time::Duration::from_millis(250)); }\n",
    )
    .unwrap();

    let cache = Arc::new(DocsCache::new(
        cache_dir.path().to_path_buf(),
        DEFAULT_LRU_CAPACITY,
    ));
    let docs_rs = DocsRsClient::new().unwrap();
    let source = Source::Path {
        path: src_dir.path().to_path_buf(),
        name: None,
    };

    // Two concurrent non-force loads both succeed; one builds and the other hits cache.
    let default_opts = LoadOptions::default();
    let (a, b) = tokio::join!(
        sources::load(&cache, &docs_rs, &source, &default_opts, None),
        sources::load(&cache, &docs_rs, &source, &default_opts, None),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(
        a.from_cache, b.from_cache,
        "expected exactly one build and one cache hit under single-flight lock"
    );

    // A concurrent `force: true` load during an in-flight build also serializes cleanly.
    let force_opts = LoadOptions {
        features: FeatureOptions::Auto,
        members: None,
        force: true,
        deadline: None,
    };
    let (c, d) = tokio::join!(
        sources::load(&cache, &docs_rs, &source, &force_opts, None),
        sources::load(&cache, &docs_rs, &source, &default_opts, None),
    );
    assert!(c.is_ok(), "force load failed: {c:?}");
    assert!(d.is_ok(), "concurrent load during force failed: {d:?}");
}

#[cfg(unix)]
#[test]
fn concurrent_git_and_registry_loads_serialize_under_single_flight_lock() {
    use rust_docs_mcp::cache::write_atomic;

    let call_cache_crate =
        |cache_dir: &Path, args: Value, extra_env: &[(&str, String)]| -> String {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"));
            cmd.arg("--cache-dir")
                .arg(cache_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            let mut child = cmd.spawn().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            send_json(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "clientInfo": { "name": "race-client", "version": "1.0" }
                    }
                }),
            );
            let _ = read_json_line(&mut stdout);
            send_json(
                &mut stdin,
                &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            );
            send_json(
                &mut stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": { "name": "cache_crate", "arguments": args }
                }),
            );
            let resp = read_json_line(&mut stdout);
            drop(stdin);
            assert!(child.wait().unwrap().success());
            assert_ne!(resp["result"]["isError"], true, "got: {resp}");
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        };

    // 1. Concurrent Git loads across two OS processes sharing one cache dir.
    let repo_dir = TempDir::new().unwrap();
    let git_cache_dir = TempDir::new().unwrap();
    let helper_dir = TempDir::new().unwrap();
    let fake_ssh = write_fake_ssh_script(helper_dir.path());
    write_feature_fixture(repo_dir.path(), "git-race");
    fs::write(
        repo_dir.path().join("build.rs"),
        "fn main() { std::thread::sleep(std::time::Duration::from_millis(250)); }\n",
    )
    .unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."],
        &["commit", "-m", "init"],
    ] {
        let out = Command::new("git")
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .current_dir(repo_dir.path())
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@e")
            .output()
            .unwrap();
        assert!(out.status.success());
    }
    let git_url = format!("ssh://test@localhost{}", repo_dir.path().display());
    let ssh_str = fake_ssh.to_string_lossy().into_owned();
    let (g1, g2) = std::thread::scope(|s| {
        let t1 = s.spawn(|| {
            call_cache_crate(
                git_cache_dir.path(),
                json!({ "source": { "type": "git", "url": git_url } }),
                &[("GIT_SSH_COMMAND", ssh_str.clone())],
            )
        });
        let t2 = s.spawn(|| {
            call_cache_crate(
                git_cache_dir.path(),
                json!({ "source": { "type": "git", "url": git_url } }),
                &[("GIT_SSH_COMMAND", ssh_str.clone())],
            )
        });
        (t1.join().unwrap(), t2.join().unwrap())
    });
    assert_ne!(
        g1.starts_with("Already cached:"),
        g2.starts_with("Already cached:"),
        "expected one git build and one cache hit:\n1: {g1}\n2: {g2}"
    );

    // Concurrent force + normal git load also serialize cleanly.
    let (gf, gn) = std::thread::scope(|s| {
        let t1 = s.spawn(|| {
            call_cache_crate(
                git_cache_dir.path(),
                json!({ "source": { "type": "git", "url": git_url }, "force": true }),
                &[("GIT_SSH_COMMAND", ssh_str.clone())],
            )
        });
        let t2 = s.spawn(|| {
            call_cache_crate(
                git_cache_dir.path(),
                json!({ "source": { "type": "git", "url": git_url } }),
                &[("GIT_SSH_COMMAND", ssh_str.clone())],
            )
        });
        (t1.join().unwrap(), t2.join().unwrap())
    });
    assert!(gf.contains("git-race"));
    assert!(gn.contains("git-race"));

    // 2. Concurrent Registry loads (using local crates.io CARGO_HOME dir + explicit feature variant).
    let reg_cache_dir = TempDir::new().unwrap();
    let cargo_home = TempDir::new().unwrap();
    let reg_src = cargo_home
        .path()
        .join("registry/src/index.crates.io-6f17d22bba15001f/reg-race-0.1.0");
    fs::create_dir_all(reg_src.join("src")).unwrap();
    fs::write(
        reg_src.join("Cargo.toml"),
        "[package]\nname = \"reg-race\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        reg_src.join("build.rs"),
        "fn main() { std::thread::sleep(std::time::Duration::from_millis(250)); }\n",
    )
    .unwrap();
    fs::write(reg_src.join("src/lib.rs"), "pub fn reg_fn() {}\n").unwrap();
    // Seed default docs.json so exact version 0.1.0 resolves offline without crates.io HTTP.
    let reg_cache = DocsCache::new(reg_cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let minimal = br#"{"root":0,"format_version":61,"index":{"0":{"id":0,"name":"reg_race","inner":{"module":{"items":[]}}}},"paths":{}}"#;
    write_atomic(
        &reg_cache.crate_json_path(
            &"reg-race".parse().unwrap(),
            &CrateVersion::new("0.1.0".parse().unwrap()),
        ),
        minimal,
    )
    .unwrap();
    let ch_str = cargo_home.path().to_string_lossy().into_owned();
    let (r1, r2) = std::thread::scope(|s| {
        let t1 = s.spawn(|| {
            call_cache_crate(
                reg_cache_dir.path(),
                json!({
                    "source": { "type": "registry", "crate": "reg-race", "version": "0.1.0" },
                    "all_features": true
                }),
                &[("CARGO_HOME", ch_str.clone())],
            )
        });
        let t2 = s.spawn(|| {
            call_cache_crate(
                reg_cache_dir.path(),
                json!({
                    "source": { "type": "registry", "crate": "reg-race", "version": "0.1.0" },
                    "all_features": true
                }),
                &[("CARGO_HOME", ch_str.clone())],
            )
        });
        (t1.join().unwrap(), t2.join().unwrap())
    });
    assert_ne!(
        r1.starts_with("Already cached:"),
        r2.starts_with("Already cached:"),
        "expected one registry build and one cache hit:\n1: {r1}\n2: {r2}"
    );
}

#[tokio::test]
async fn remove_crate_waits_for_in_progress_build_slot_lock() {
    use std::sync::Arc;

    let src_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    let marker = cache_dir.path().join("building");
    fs::create_dir_all(src_dir.path().join("src")).unwrap();
    fs::write(
        src_dir.path().join("Cargo.toml"),
        "[package]\nname = \"lock-rm\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(src_dir.path().join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

    let cache = Arc::new(DocsCache::new(
        cache_dir.path().to_path_buf(),
        DEFAULT_LRU_CAPACITY,
    ));
    let docs_rs = DocsRsClient::new().unwrap();
    let source = Source::Path {
        path: src_dir.path().to_path_buf(),
        name: None,
    };
    // Initial cache so the slot exists on disk for remove_crate to discover.
    sources::load(&cache, &docs_rs, &source, &LoadOptions::default(), None)
        .await
        .unwrap();

    // Add a slow build.rs that signals once the build holds the slot lock.
    fs::write(
        src_dir.path().join("build.rs"),
        format!(
            "fn main() {{ std::fs::write(\"{}\", \"1\").unwrap(); std::thread::sleep(std::time::Duration::from_millis(600)); }}\n",
            marker.display()
        ),
    )
    .unwrap();

    let build_cache = Arc::clone(&cache);
    let build_docs = docs_rs.clone();
    let build_source = source.clone();
    let build_task = tokio::spawn(async move {
        let res = sources::load(
            &build_cache,
            &build_docs,
            &build_source,
            &LoadOptions {
                features: FeatureOptions::Auto,
                members: None,
                force: true,
                deadline: None,
            },
            None,
        )
        .await;
        (res, Instant::now())
    });

    let wait_deadline = Instant::now() + Duration::from_secs(15);
    while !marker.is_file() {
        assert!(Instant::now() < wait_deadline, "build.rs did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let rm_cache = Arc::clone(&cache);
    let rm_task = tokio::spawn(async move {
        let res = remove_crate(
            &rm_cache,
            RemoveCrateParams {
                crate_name: "lock-rm".into(),
                version: None,
            },
        )
        .await;
        (res, Instant::now())
    });

    let (build_res, build_done_at) = build_task.await.unwrap();
    let (rm_res, rm_done_at) = rm_task.await.unwrap();
    assert!(
        build_res.is_ok(),
        "build failed during concurrent remove: {build_res:?}"
    );
    let rm_msg = rm_res.unwrap();
    assert!(rm_msg.starts_with("Removed lock-rm"), "got: {rm_msg}");
    assert!(
        rm_done_at >= build_done_at,
        "remove_crate must wait for the slot lock held by the active build"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_kills_entire_process_group_leaving_no_orphan() {
    let src_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    let pid_file = cache_dir.path().join("orphan.pid");
    fs::create_dir_all(src_dir.path().join("src")).unwrap();
    fs::write(
        src_dir.path().join("Cargo.toml"),
        "[package]\nname = \"orphan-test\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        src_dir.path().join("build.rs"),
        format!(
            r#"fn main() {{
    let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
    let tmp = "{}.tmp";
    std::fs::write(tmp, format!("{{}}\n{{}}\n", std::process::id(), child.id())).unwrap();
    std::fs::rename(tmp, "{}").unwrap();
    let _ = child.wait();
}}
"#,
            pid_file.display(),
            pid_file.display()
        ),
    )
    .unwrap();
    fs::write(src_dir.path().join("src/lib.rs"), "pub fn never() {}\n").unwrap();

    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let docs_rs = DocsRsClient::new().unwrap();
    let source = Source::Path {
        path: src_dir.path().to_path_buf(),
        name: None,
    };

    let handle = tokio::spawn(async move {
        let _ = sources::load(&cache, &docs_rs, &source, &LoadOptions::default(), None).await;
    });

    // Wait for build.rs to spawn `sleep 60` and record both PIDs.
    let deadline = Instant::now() + Duration::from_secs(15);
    while !pid_file.is_file() {
        assert!(Instant::now() < deadline, "timed out waiting for pid file");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pids: Vec<String> = fs::read_to_string(&pid_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(pids.len(), 2);

    // Abort the load task (simulating cancellation/drop).
    handle.abort();
    let _ = handle.await;

    // Both build.rs and its `sleep 60` grandchild must be gone promptly.
    let gone_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let any_alive = pids.iter().any(|pid| {
            Command::new("kill")
                .args(["-0", pid])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        });
        if !any_alive {
            break;
        }
        assert!(
            Instant::now() < gone_deadline,
            "orphan process still alive among PIDs {pids:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(unix)]
#[test]
fn cancel_git_clone_leaves_no_staging_dir() {
    use std::os::unix::fs::PermissionsExt as _;

    // Create a real local git repo so `git clone` completes and cancellation hits `inspect_manifest`
    // (which leaked `staging/.tmp*` before M7).
    let repo_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    let helper_dir = TempDir::new().unwrap();
    let fake_ssh = write_fake_ssh_script(helper_dir.path());
    write_feature_fixture(repo_dir.path(), "cancel-meta");
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."],
        &["commit", "-m", "init"],
    ] {
        let out = Command::new("git")
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .current_dir(repo_dir.path())
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@e")
            .output()
            .unwrap();
        assert!(out.status.success());
    }

    let real_cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let started_marker = helper_dir.path().join("metadata_started");
    let fake_bin = helper_dir.path().join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let cargo_wrap = fake_bin.join("cargo");
    fs::write(
        &cargo_wrap,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"metadata\" ]; then\n  touch \"{}\"\n  exec sleep 30\nfi\nexec \"{real_cargo}\" \"$@\"\n",
            started_marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&cargo_wrap, fs::Permissions::from_mode(0o700)).unwrap();
    let path_env = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let git_url = format!("ssh://test@localhost{}", repo_dir.path().display());

    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .env("GIT_SSH_COMMAND", &fake_ssh)
        .env("PATH", &path_env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {
                    "extensions": { "io.modelcontextprotocol/tasks": {} }
                },
                "clientInfo": { "name": "cancel-git", "version": "1.0" }
            }
        }),
    );
    let _ = read_json_line(&mut stdout);
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "cache_crate",
                "arguments": {
                    "source": { "type": "git", "url": git_url }
                }
            }
        }),
    );
    let created = read_json_line(&mut stdout);
    let task_id = created["result"]["taskId"].as_str().unwrap().to_owned();

    let deadline = Instant::now() + Duration::from_secs(15);
    while !started_marker.is_file() {
        assert!(
            Instant::now() < deadline,
            "cargo metadata (inspect_manifest) did not start in time"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "tasks/cancel", "params": { "taskId": task_id } }),
    );
    let _ = read_json_line(&mut stdout);

    let mut req_id = 10;
    loop {
        req_id += 1;
        send_json(
            &mut stdin,
            &json!({ "jsonrpc": "2.0", "id": req_id, "method": "tasks/get", "params": { "taskId": task_id } }),
        );
        let resp = read_json_line(&mut stdout);
        if resp["result"]["status"] != "working" {
            assert_eq!(resp["result"]["status"], "cancelled");
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    drop(stdin);
    assert!(child.wait().unwrap().success());

    let staging_entries: Vec<_> = fs::read_dir(cache_dir.path().join("staging"))
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    assert!(
        staging_entries.is_empty(),
        "staging directory must be empty after cancel during inspect_manifest, found: {staging_entries:?}"
    );
}

#[test]
fn mcp_stdio_cache_crate_progress_status_remove_and_conditional_tasks() {
    let src_dir = TempDir::new().unwrap();
    let slow_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    write_feature_fixture(src_dir.path(), "stdio-demo");
    write_slow_build_fixture(slow_dir.path());

    // --- Part A: Client WITHOUT tasks capability (blocking + progress notifications) ---
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "no-tasks-client", "version": "1.0" }
            }
        }),
    );
    let _init = read_json_line(&mut stdout);
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    // Verify tool list & annotations & no polling tool.
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    );
    let list = read_json_line(&mut stdout);
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().all(|t| t["name"] != "cache_operations"));
    let rm = tools.iter().find(|t| t["name"] == "remove_crate").unwrap();
    assert_eq!(rm["annotations"]["destructiveHint"], true);
    let st = tools.iter().find(|t| t["name"] == "cache_status").unwrap();
    assert_eq!(st["annotations"]["readOnlyHint"], true);
    assert!(
        st.get("outputSchema").is_some(),
        "cache_status must expose outputSchema"
    );
    let cc = tools.iter().find(|t| t["name"] == "cache_crate").unwrap();
    let cc_desc = cc["description"].as_str().unwrap();
    assert!(
        cc_desc.contains("build locally") && cc_desc.contains("build code"),
        "cache_crate description must warn about local build execution: {cc_desc}"
    );

    // Call cache_crate with progressToken -> must emit notifications/progress then Complete result.
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "cache_crate",
                "_meta": { "progressToken": "tok-1" },
                "arguments": {
                    "source": { "type": "path", "path": src_dir.path().to_str().unwrap() }
                }
            }
        }),
    );
    let mut progress_steps = Vec::new();
    let final_resp = loop {
        let msg = read_json_line(&mut stdout);
        if msg["method"] == "notifications/progress" {
            assert_eq!(msg["params"]["progressToken"], "tok-1");
            progress_steps.push(msg["params"]["progress"].as_f64().unwrap() as u32);
        } else {
            break msg;
        }
    };
    assert_eq!(final_resp["id"], 3);
    assert!(
        final_resp["result"]["taskId"].is_null(),
        "must NOT return task without client capability"
    );
    assert_ne!(final_resp["result"]["isError"], true);
    assert!(
        progress_steps.contains(&1) && progress_steps.contains(&2) && progress_steps.contains(&3),
        "got steps: {progress_steps:?}"
    );

    // Call cache_status and remove_crate over stdio.
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "cache_status", "arguments": {} } }),
    );
    let status_resp = read_json_line(&mut stdout);
    assert!(
        status_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stdio-demo")
    );
    assert!(
        status_resp["result"]["structuredContent"]["entries"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|e| e["name"] == "stdio-demo")),
        "cache_status must emit structuredContent: {status_resp}"
    );

    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "remove_crate", "arguments": { "crate": "stdio-demo" } } }),
    );
    let rm_resp = read_json_line(&mut stdout);
    assert!(
        rm_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Removed stdio-demo")
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());

    // --- Part B: Client WITH tasks capability (MCP Task + tasks/get + tasks/cancel) ---
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {
                    "extensions": { "io.modelcontextprotocol/tasks": {} }
                },
                "clientInfo": { "name": "tasks-client", "version": "1.0" }
            }
        }),
    );
    let _init = read_json_line(&mut stdout);
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    // Invalid params must fail synchronously (not spawn a task).
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "cache_crate",
                "arguments": {
                    "source": { "type": "registry", "crate": "serde" },
                    "all_features": true,
                    "features": ["derive"]
                }
            }
        }),
    );
    let bad = read_json_line(&mut stdout);
    assert_eq!(bad["result"]["isError"], true);
    assert!(bad["result"]["taskId"].is_null());

    // Valid call returns a Task immediately; poll `tasks/get` to completion.
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "cache_crate",
                "arguments": {
                    "source": { "type": "path", "path": src_dir.path().to_str().unwrap() }
                }
            }
        }),
    );
    let created = read_json_line(&mut stdout);
    let task_id = created["result"]["taskId"]
        .as_str()
        .expect("expected taskId")
        .to_owned();
    assert_eq!(created["result"]["status"], "working");

    let mut req_id = 10;
    let completed = loop {
        req_id += 1;
        send_json(
            &mut stdin,
            &json!({ "jsonrpc": "2.0", "id": req_id, "method": "tasks/get", "params": { "taskId": task_id } }),
        );
        let resp = read_json_line(&mut stdout);
        if resp["result"]["status"] != "working" {
            break resp;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(completed["result"]["status"], "completed");
    assert!(
        completed["result"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Cached: stdio-demo")
    );

    // Spawn slow build task and cancel it via `tasks/cancel` — must settle cancelled fast!
    let start = Instant::now();
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "tools/call",
            "params": {
                "name": "cache_crate",
                "arguments": {
                    "source": { "type": "path", "path": slow_dir.path().to_str().unwrap() }
                }
            }
        }),
    );
    let slow_created = read_json_line(&mut stdout);
    let slow_id = slow_created["result"]["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    std::thread::sleep(Duration::from_millis(150));
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 101, "method": "tasks/cancel", "params": { "taskId": slow_id } }),
    );
    let _ack = read_json_line(&mut stdout);

    let cancelled = loop {
        req_id += 1;
        send_json(
            &mut stdin,
            &json!({ "jsonrpc": "2.0", "id": req_id, "method": "tasks/get", "params": { "taskId": slow_id } }),
        );
        let resp = read_json_line(&mut stdout);
        if resp["result"]["status"] != "working" {
            break resp;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(cancelled["result"]["status"], "cancelled");
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "cancellation should abort slow 15s build promptly, took {:?}",
        start.elapsed()
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn mcp_progress_strictly_increases_for_two_member_workspace() {
    let ws_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    write_workspace_fixture(ws_dir.path());

    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
        .arg("--cache-dir")
        .arg(cache_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "prog-test", "version": "1.0" }
            }
        }),
    );
    let _ = read_json_line(&mut stdout);
    send_json(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    send_json(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "cache_crate",
                "_meta": { "progressToken": "ws-prog" },
                "arguments": {
                    "source": { "type": "path", "path": ws_dir.path().to_str().unwrap() }
                }
            }
        }),
    );
    let mut steps = Vec::new();
    let resp = loop {
        let msg = read_json_line(&mut stdout);
        if msg["method"] == "notifications/progress" {
            assert_eq!(msg["params"]["progressToken"], "ws-prog");
            steps.push(msg["params"]["progress"].as_f64().unwrap());
        } else {
            break msg;
        }
    };
    assert_ne!(resp["result"]["isError"], true, "got: {resp}");
    assert!(
        steps.len() >= 5,
        "expected at least 5 progress notifications for 2-member workspace, got: {steps:?}"
    );
    assert!(
        steps.windows(2).all(|w| w[0] < w[1]),
        "progress values must strictly increase, got: {steps:?}"
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn parse_cache_request_rejects_invalid_tagged_sources() {
    let bad = CacheCrateParams {
        source: SourceParam::Path {
            path: "   ".into(),
            crate_name: None,
        },
        members: None,
        features: None,
        no_default_features: None,
        all_features: None,
        force: false,
    };
    assert!(parse_cache_request(bad).is_err());

    // Empty `members: []` must be rejected (L9).
    let empty_members = CacheCrateParams {
        source: SourceParam::Path {
            path: "/tmp/ws".into(),
            crate_name: None,
        },
        members: Some(Vec::new()),
        features: None,
        no_default_features: None,
        all_features: None,
        force: false,
    };
    assert!(parse_cache_request(empty_members).is_err());

    let ok = CacheCrateParams {
        source: SourceParam::Registry {
            crate_name: "serde".into(),
            version: Some("^1.0".into()),
        },
        members: None,
        features: Some(vec!["derive".into()]),
        no_default_features: None,
        all_features: None,
        force: false,
    };
    let (src, opts) = parse_cache_request(ok).unwrap();
    assert_eq!(
        src,
        Source::Registry {
            name: "serde".parse().unwrap(),
            version: VersionSpec::Req("^1.0".parse().unwrap()),
        }
    );
    assert_eq!(
        opts.features,
        FeatureOptions::Selected {
            features: vec!["derive".into()],
            no_default_features: true
        }
    );
}

#[tokio::test]
#[ignore = "requires network access to crates.io and docs.rs"]
async fn live_registry_falls_back_to_local_build_for_pre_2025_release() {
    let cache_dir = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let docs_rs = DocsRsClient::new().unwrap();
    let loaded = sources::load(
        &cache,
        &docs_rs,
        &Source::Registry {
            name: "cfg-if".parse().unwrap(),
            // docs.rs rebuilt 1.0.0 with rustdoc JSON; it has none for this superseded release.
            version: "0.1.10".parse().unwrap(),
        },
        &LoadOptions::default(),
        None,
    )
    .await
    .unwrap();
    assert!(!matches!(loaded.origin, SourceOrigin::DocsRs));
    assert!(loaded.entries[0].json_path.is_file());
}

#[tokio::test]
async fn path_build_does_not_mark_concurrent_source_edit_as_fresh_but_absorbs_cargo_lock() {
    let docs_rs = DocsRsClient::new().unwrap();

    // 1. Non-Cargo.lock edit during build must not be recorded as fresh.
    let edited_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    write_feature_fixture(edited_dir.path(), "edit-during-build");
    fs::write(edited_dir.path().join("src/extra.txt"), "v1\n").unwrap();
    fs::write(
        edited_dir.path().join("build.rs"),
        r#"fn main() {
    let p = std::path::Path::new("src/extra.txt");
    if std::fs::read_to_string(p).unwrap_or_default().trim() == "v1" {
        std::fs::write(p, "v2\n").unwrap();
    }
}
"#,
    )
    .unwrap();

    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let src = Source::Path {
        path: edited_dir.path().to_path_buf(),
        name: None,
    };
    let opts = LoadOptions::default();

    let first = sources::load(&cache, &docs_rs, &src, &opts, None)
        .await
        .unwrap();
    assert!(!first.from_cache);

    let second = sources::load(&cache, &docs_rs, &src, &opts, None)
        .await
        .unwrap();
    assert!(
        !second.from_cache,
        "edit made during the first build must invalidate cache on the next load"
    );

    let third = sources::load(&cache, &docs_rs, &src, &opts, None)
        .await
        .unwrap();
    assert!(third.from_cache, "subsequent clean load should hit cache");

    // 2. Cargo writing Cargo.lock on first build without other edits stays fresh.
    let lock_dir = TempDir::new().unwrap();
    write_feature_fixture(lock_dir.path(), "lock-only");
    assert!(!lock_dir.path().join("Cargo.lock").exists());
    let lock_src = Source::Path {
        path: lock_dir.path().to_path_buf(),
        name: None,
    };
    let a = sources::load(&cache, &docs_rs, &lock_src, &opts, None)
        .await
        .unwrap();
    assert!(!a.from_cache);
    assert!(
        lock_dir.path().join("Cargo.lock").is_file(),
        "cargo should have written Cargo.lock during the build"
    );
    let b = sources::load(&cache, &docs_rs, &lock_src, &opts, None)
        .await
        .unwrap();
    assert!(
        b.from_cache,
        "Cargo.lock written by cargo during build should be absorbed as fresh"
    );
}

#[tokio::test]
async fn read_tools_read_feature_variant_builds() {
    use mock_http::{MockHttp, response};
    use rmcp::handler::server::wrapper::Parameters;
    use rust_docs_mcp::cache::{CacheSlot, write_atomic};
    use rust_docs_mcp::docs_rs::Endpoints;
    use rust_docs_mcp::mcp::{McpServer, ToolError};
    use rust_docs_mcp::overview::{CrateOverviewParams, OverviewSection, crate_overview};
    use rust_docs_mcp::search::SearchItemsParams;

    let src_dir = TempDir::new().unwrap();
    let cache_dir = TempDir::new().unwrap();
    write_feature_fixture(src_dir.path(), "feat-read");
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    // crates.io lists a `reg-feat` release newer than any cached one; all else fails.
    let index = MockHttp::start(|path| match path.rsplit('/').next().unwrap_or_default() {
        "reg-feat" => response(
            "200 OK",
            br#"{"name":"reg-feat","vers":"0.3.0","cksum":"","yanked":false}"#,
        ),
        _ => response("500 Internal Server Error", b""),
    });
    let docs_rs = DocsRsClient::with_endpoints(Endpoints {
        index: index.url(),
        docs: index.url(),
        archive: index.url(),
    })
    .unwrap();
    let source = Source::Path {
        path: src_dir.path().to_path_buf(),
        name: None,
    };
    let path_param = SourceParam::Path {
        path: src_dir.path().display().to_string(),
        crate_name: None,
    };
    let feature_opts = |feature: &str| LoadOptions {
        features: FeatureOptions::new(Some(vec![feature.into()]), None, None).unwrap(),
        members: None,
        force: false,
        deadline: None,
    };
    let overview = |features: Option<Vec<String>>| {
        crate_overview(
            &cache,
            &docs_rs,
            CrateOverviewParams {
                crate_name: "feat-read".into(),
                version: None,
                sections: Some(vec![OverviewSection::Structure]),
                max_depth: None,
                focus: None,
                source: Some(path_param.clone()),
                member: None,
                features,
                no_default_features: None,
                all_features: None,
            },
        )
    };

    // 1. With only an `axum` build cached, omitted features read that build.
    let axum = sources::load(&cache, &docs_rs, &source, &feature_opts("axum"), None)
        .await
        .unwrap();
    let (sole_md, _) = overview(None).await.unwrap();
    assert!(sole_md.contains("axum_handler"), "got:\n{sole_md}");

    // 2. With `actix` cached too, omitted features name both builds; explicit ones pick one.
    let actix = sources::load(&cache, &docs_rs, &source, &feature_opts("actix"), None)
        .await
        .unwrap();
    let ambiguous = overview(None).await.unwrap_err();
    assert!(
        ambiguous.contains("actix") && ambiguous.contains("axum"),
        "got: {ambiguous}"
    );
    let (actix_md, _) = overview(Some(vec!["actix".into()])).await.unwrap();
    assert!(actix_md.contains("actix_handler"), "got:\n{actix_md}");
    assert!(!actix_md.contains("axum_handler"), "got:\n{actix_md}");
    // Without `structure`, feature options select nothing, so an uncached set is fine.
    let (features_md, _) = crate_overview(
        &cache,
        &docs_rs,
        CrateOverviewParams {
            crate_name: "feat-read".into(),
            version: None,
            sections: Some(vec![OverviewSection::Features]),
            max_depth: None,
            focus: None,
            source: Some(path_param.clone()),
            member: None,
            features: Some(vec!["default_feat".into()]),
            no_default_features: None,
            all_features: None,
        },
    )
    .await
    .unwrap();
    assert!(features_md.contains("`actix`"), "got:\n{features_md}");
    // Conflicting options still fail, even though they select nothing here.
    let conflict = crate_overview(
        &cache,
        &docs_rs,
        CrateOverviewParams {
            crate_name: "feat-read".into(),
            version: None,
            sections: Some(vec![OverviewSection::Features]),
            max_depth: None,
            focus: None,
            source: Some(path_param.clone()),
            member: None,
            features: Some(vec!["axum".into()]),
            no_default_features: None,
            all_features: Some(true),
        },
    )
    .await
    .unwrap_err();
    assert!(conflict.contains("all_features"), "got: {conflict}");

    // Registry `reg-feat`: 0.1.0 holds automatic docs and `axum`; 0.2.0 holds `axum` and
    // `actix`. `reg-sole` 0.1.0 holds automatic docs; 0.2.0 holds only `axum`. `reg-pick`
    // 0.1.0 holds only `axum` and `actix`. The axum build stands in for automatic docs.
    let variant_path = |name: &str, version: &str, feature: Option<&str>| {
        let slot = CacheSlot::registry(
            name.parse().unwrap(),
            CrateVersion::new(version.parse().unwrap()),
        );
        let key = feature.map(|f| feature_opts(f).features.variant_key().unwrap().unwrap());
        cache.slot_variant_json_path(&slot, None, key.as_deref())
    };
    let axum_json = fs::read(&axum.entries[0].json_path).unwrap();
    let actix_json = fs::read(&actix.entries[0].json_path).unwrap();
    for (path, json) in [
        (variant_path("reg-feat", "0.1.0", None), &axum_json),
        (variant_path("reg-feat", "0.1.0", Some("axum")), &axum_json),
        (variant_path("reg-feat", "0.2.0", Some("axum")), &axum_json),
        (
            variant_path("reg-feat", "0.2.0", Some("actix")),
            &actix_json,
        ),
        (variant_path("reg-sole", "0.1.0", None), &axum_json),
        (variant_path("reg-sole", "0.2.0", Some("axum")), &axum_json),
        (variant_path("reg-pick", "0.1.0", Some("axum")), &axum_json),
        (
            variant_path("reg-pick", "0.1.0", Some("actix")),
            &actix_json,
        ),
    ] {
        write_atomic(&path, json).unwrap();
    }
    // Written later, as `cache_crate` would build them.
    let default_feat_path = variant_path("reg-feat", "0.1.0", Some("default_feat"));
    let pick_automatic_path = variant_path("reg-pick", "0.2.0", None);
    let sole_actix_path = variant_path("reg-sole", "0.2.0", Some("actix"));
    let newer_actix_path = variant_path("reg-feat", "0.2.1", Some("actix"));
    let pick_keys =
        ["axum", "actix"].map(|f| feature_opts(f).features.variant_key().unwrap().unwrap());

    let server = McpServer::new(cache, docs_rs);
    let get_item = |crate_name: &str,
                    version: Option<&str>,
                    path: &str,
                    source: Option<SourceParam>,
                    features: Option<Vec<String>>| {
        let mut p = get_item_params(crate_name, path);
        p.version = version.map(str::to_owned);
        p.source = source;
        p.features = features;
        server.lookup_item(p)
    };

    let err = get_item(
        "feat-read",
        None,
        "axum_handler",
        Some(path_param.clone()),
        None,
    )
    .await
    .unwrap_err();
    let ToolError::SourceLoad(SourceLoadError::Invalid(msg)) = &err else {
        panic!("expected an ambiguous-variant error, got: {err:?}");
    };
    assert!(msg.contains("actix") && msg.contains("axum"), "got: {msg}");

    let axum_md = get_item(
        "feat-read",
        None,
        "axum_handler",
        Some(path_param.clone()),
        Some(vec!["axum".into()]),
    )
    .await
    .unwrap();
    assert!(axum_md.contains("axum_handler"), "got:\n{axum_md}");

    let actix_search = server
        .search_items(Parameters(SearchItemsParams {
            crate_name: "feat-read".into(),
            version: None,
            query: Some("handler".into()),
            mode: None,
            kind: None,
            path: None,
            limit: Some(10),
            source: Some(path_param),
            member: None,
            features: Some(vec!["actix".into()]),
            no_default_features: None,
            all_features: None,
        }))
        .await
        .unwrap();
    assert!(
        actix_search.text.contains("actix_handler"),
        "got:\n{}",
        actix_search.text
    );
    assert!(
        !actix_search.text.contains("axum_handler"),
        "got:\n{}",
        actix_search.text
    );

    // 3. Omitted features skip 0.2.0, whose two builds no read can choose between.
    let readable = get_item("reg-feat", None, "axum_handler", None, None)
        .await
        .unwrap();
    assert!(readable.contains("reg-feat 0.1.0"), "got:\n{readable}");
    // A version whose only build is one variant is readable, so it beats older automatic docs.
    let sole = get_item("reg-sole", None, "axum_handler", None, None)
        .await
        .unwrap();
    assert!(sole.contains("reg-sole 0.2.0"), "got:\n{sole}");
    // Once a second build makes 0.2.0 need a choice, the next read falls back to 0.1.0.
    write_atomic(&sole_actix_path, &actix_json).unwrap();
    let older = get_item("reg-sole", None, "axum_handler", None, None)
        .await
        .unwrap();
    assert!(older.contains("reg-sole 0.1.0"), "got:\n{older}");

    // When every cached version needs that choice, the read asks for it without crates.io.
    let err = get_item("reg-pick", None, "axum_handler", None, None)
        .await
        .unwrap_err();
    let ToolError::SourceLoad(SourceLoadError::Invalid(msg)) = &err else {
        panic!("expected an ambiguous-variant error, got: {err:?}");
    };
    assert!(
        pick_keys.iter().all(|key| msg.contains(key.as_str())),
        "got: {msg}"
    );
    // Once readable docs exist, the next read uses them at once.
    write_atomic(&pick_automatic_path, &axum_json).unwrap();
    let picked = get_item("reg-pick", None, "axum_handler", None, None)
        .await
        .unwrap();
    assert!(picked.contains("reg-pick 0.2.0"), "got:\n{picked}");

    // 4. Each feature set resolves `latest` on its own, even right after another one did.
    let latest_actix = get_item(
        "reg-feat",
        None,
        "actix_handler",
        None,
        Some(vec!["actix".into()]),
    )
    .await
    .unwrap();
    assert!(
        latest_actix.contains("reg-feat 0.2.0"),
        "got:\n{latest_actix}"
    );

    // 5. An exact version reads its cached build.
    let exact = server
        .search_items(Parameters(SearchItemsParams {
            crate_name: "reg-feat".into(),
            version: Some("0.1.0".into()),
            query: Some("axum".into()),
            mode: None,
            kind: None,
            path: None,
            limit: Some(10),
            source: None,
            member: None,
            features: Some(vec!["axum".into()]),
            no_default_features: None,
            all_features: None,
        }))
        .await
        .unwrap();
    assert!(
        exact.text.contains("reg-feat 0.1.0"),
        "got:\n{}",
        exact.text
    );
    assert!(exact.text.contains("axum_handler"), "got:\n{}", exact.text);

    // 6. An uncached feature set asks for `cache_crate`. Once that build exists, the same
    // read finds it, although crates.io lists a newer release.
    let read_default_feat = || {
        get_item(
            "reg-feat",
            None,
            "axum_handler",
            None,
            Some(vec!["default_feat".into()]),
        )
    };
    let err = read_default_feat().await.unwrap_err();
    let ToolError::SourceLoad(SourceLoadError::Invalid(msg)) = &err else {
        panic!("expected a not-cached error, got: {err:?}");
    };
    assert!(
        msg.contains("(default_feat)") && msg.contains("cache_crate"),
        "got: {msg}"
    );
    write_atomic(&default_feat_path, &axum_json).unwrap();
    let built = read_default_feat().await.unwrap();
    assert!(built.contains("reg-feat 0.1.0"), "got:\n{built}");

    // 7. A feature read sees a newer cached build of its feature set at once (step 4 read 0.2.0).
    write_atomic(&newer_actix_path, &actix_json).unwrap();
    let newer = get_item(
        "reg-feat",
        None,
        "actix_handler",
        None,
        Some(vec!["actix".into()]),
    )
    .await
    .unwrap();
    assert!(newer.contains("reg-feat 0.2.1"), "got:\n{newer}");
}

#[tokio::test]
async fn canonical_registry_names_resolve_across_dash_and_underscore_and_share_cache() {
    use common::crate_archive::{crate_archive, sha256_hex};
    use common::mock_http::{MockHttp, response};
    use rust_docs_mcp::cache::{CacheError, CacheSlot, write_atomic};
    use rust_docs_mcp::docs_rs::Endpoints;
    use rust_docs_mcp::mcp::McpServer;
    use rust_docs_mcp::overview::{CrateOverviewParams, OverviewSection, crate_overview};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    let minimal_docs = |root_name: &str| {
        format!(
            r#"{{"root":0,"format_version":61,"index":{{"0":{{"id":0,"name":"{root_name}","visibility":"public","inner":{{"module":{{"items":[1]}}}}}},"1":{{"id":1,"name":"Marker","visibility":"public","inner":{{"struct":{{"kind":"unit","generics":{{}},"impls":[]}}}}}}}},"paths":{{"0":{{"crate_id":0,"path":["{root_name}"]}},"1":{{"crate_id":0,"path":["{root_name}","Marker"]}}}}}}"#
        )
        .into_bytes()
    };

    let util_docs = minimal_docs("demo_util");
    let util_docs_srv = util_docs.clone();
    let json_docs = minimal_docs("demo_json");
    let mixed_docs = minimal_docs("foo_bar_baz");
    // Synthetic crate names ensure `$CARGO_HOME/registry/src` never shadows the mock archive.
    let json_archive = crate_archive(
        "demo_json-0.1.0",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"demo_json\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\ndefault = [\"std\"]\nstd = []\n",
            ),
            ("src/lib.rs", "pub struct Marker;\n"),
        ],
    );
    let legacy_archive = crate_archive(
        "legacy_case-0.1.0",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"legacy_case\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("src/lib.rs", "pub struct Marker;\n"),
        ],
    );
    let json_index = format!(
        r#"{{"name":"demo_json","vers":"0.1.0","deps":[],"cksum":"{}","features":{{"default":["std"],"std":[]}},"yanked":false}}"#,
        sha256_hex(&json_archive)
    );
    let legacy_index = format!(
        r#"{{"name":"legacy_case","vers":"0.1.0","deps":[],"cksum":"{}","features":{{}},"yanked":false}}"#,
        sha256_hex(&legacy_archive)
    );
    let util_index =
        "{\"name\":\"demo-util\",\"vers\":\"0.3.30\",\"deps\":[],\"cksum\":\"\",\"features\":{\"alloc\":[]},\"yanked\":false}\n\
         {\"name\":\"demo-util\",\"vers\":\"0.3.31\",\"deps\":[],\"cksum\":\"\",\"features\":{\"alloc\":[]},\"yanked\":false}\n"
            .to_owned();
    let mixed_index =
        r#"{"name":"foo-bar_baz","vers":"0.2.0","deps":[],"cksum":"","features":{},"yanked":false}"#
            .to_owned();

    let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let hits_srv = Arc::clone(&hits);
    let server_http = MockHttp::start(move |path| {
        hits_srv.lock().unwrap().push(path.to_owned());
        match path {
            "/de/mo/demo-util" => response("200 OK", util_index.as_bytes()),
            "/crate/demo-util/0.3.30/json" | "/crate/demo-util/0.3.31/json" => {
                response("200 OK", &util_docs_srv)
            }
            "/de/mo/demo_json" => response("200 OK", json_index.as_bytes()),
            "/crate/demo_json/0.1.0/json" => response("200 OK", &json_docs),
            "/demo_json/demo_json-0.1.0.crate" => response("200 OK", &json_archive),
            "/le/ga/legacy_case" => response("200 OK", legacy_index.as_bytes()),
            "/legacy_case/legacy_case-0.1.0.crate" => response("200 OK", &legacy_archive),
            "/fo/o-/foo-bar_baz" => response("200 OK", mixed_index.as_bytes()),
            "/crate/foo-bar_baz/0.2.0/json" => response("200 OK", &mixed_docs),
            "/in/fl/inflector" => response(
                "200 OK",
                b"{\"name\":\"inflector\",\"vers\":\"0.11.3\",\"yanked\":false}\n\
                  {\"name\":\"Inflector\",\"vers\":\"0.11.4\",\"yanked\":false}\n",
            ),
            "/bo/gu/bogus-name" => response(
                "200 OK",
                b"{\"name\":\"../evil\",\"vers\":\"0.1.0\",\"yanked\":false}\n\
                  {\"name\":\"other-crate\",\"vers\":\"0.1.0\",\"yanked\":false}\n",
            ),
            "/er/r_/err_crate" => response("500 Internal Server Error", b""),
            _ => response("404 Not Found", b""),
        }
    });
    let take_hits = || std::mem::take(&mut *hits.lock().unwrap());

    let docs_rs = DocsRsClient::with_endpoints(Endpoints {
        index: server_http.url(),
        docs: server_http.url(),
        archive: server_http.url(),
    })
    .unwrap();

    // 0. `DocsRsClient::resolve_crate` prefers the newest valid matching `name` across index
    // lines (`Inflector`) and ignores unsafe/unrelated names in favor of the matched spelling.
    let inflector = docs_rs
        .resolve_crate(&"inflector".parse().unwrap(), &VersionSpec::Latest)
        .await
        .unwrap();
    assert_eq!(inflector.name.as_str(), "Inflector");
    assert_eq!(inflector.version.to_string(), "0.11.4");
    let bogus = docs_rs
        .resolve_crate(&"bogus_name".parse().unwrap(), &VersionSpec::Latest)
        .await
        .unwrap();
    assert_eq!(bogus.name.as_str(), "bogus-name");
    take_hits();

    // 0b. `rustdoc://demo_util/latest/source/src/lib.rs` resolves canonically to `demo-util`,
    // reads the cached source file, populates TTL, and alias completions find versions/paths.
    {
        use rmcp::model::{
            ClientJsonRpcMessage, ClientRequest, CompleteRequest, CompleteRequestParams,
            ReadResourceRequest, ReadResourceRequestParams, RequestId, ServerJsonRpcMessage,
            ServerResult,
        };
        use rmcp::service::serve_directly;
        use rmcp::transport::OneshotTransport;

        let res_dir = TempDir::new().unwrap();
        write_atomic(
            &res_dir
                .path()
                .join("crates/demo-util/0.3.31/source/src/lib.rs"),
            b"pub struct Marker;\n",
        )
        .unwrap();
        let res_server = McpServer::new(
            DocsCache::new(res_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
            docs_rs.clone(),
        );
        let msg = ClientJsonRpcMessage::request(
            ClientRequest::ReadResourceRequest(ReadResourceRequest::new(
                ReadResourceRequestParams::new("rustdoc://demo_util/latest/source/src/lib.rs"),
            )),
            RequestId::Number(1),
        );
        let (transport, mut rx) = OneshotTransport::new(msg);
        let running = serve_directly(res_server.clone(), transport, None);
        let reply = rx.recv().await.expect("expected resource response");
        let _ = running.waiting().await;
        match reply {
            ServerJsonRpcMessage::Response(resp) => match resp.result {
                ServerResult::ReadResourceResult(res) => {
                    let body = serde_json::to_string(&res).unwrap();
                    assert!(
                        body.contains("pub struct Marker;"),
                        "alias source resource must return file text, got: {body}"
                    );
                }
                other => panic!("unexpected resource result: {other:?}"),
            },
            other => panic!("unexpected resource reply: {other:?}"),
        }
        take_hits();

        let cached_out = rust_docs_mcp::cli::call_tool(
            res_server.clone(),
            "cache_crate",
            r#"{"source":{"type":"registry","crate":"demo_util"}}"#,
        )
        .await
        .unwrap();
        assert!(cached_out.contains("demo-util 0.3.31"), "got: {cached_out}");
        assert!(
            res_dir
                .path()
                .join("crates/demo-util/0.3.31/docs.json")
                .is_file()
        );
        let post_hits = take_hits();
        assert!(
            !post_hits.iter().any(|p| p.contains("/de/mo/")),
            "expected TTL hit without extra sparse-index fetches, got: {post_hits:?}"
        );

        // Completions for `version` and `path` under alias `demo_util` find canonical `demo-util`.
        for (arg_name, arg_val, expected) in [
            ("version", "0.3", "0.3.31"),
            ("path", "Mar", "demo_util::Marker"),
        ] {
            let req: CompleteRequestParams = serde_json::from_value(json!({
                "ref": { "type": "ref/resource", "uri": "rustdoc://{crate}/{version}/item/{path}" },
                "argument": { "name": arg_name, "value": arg_val },
                "context": { "arguments": { "crate": "demo_util", "version": "latest" } }
            }))
            .unwrap();
            let cmsg = ClientJsonRpcMessage::request(
                ClientRequest::CompleteRequest(CompleteRequest::new(req)),
                RequestId::Number(2),
            );
            let (ctransport, mut crx) = OneshotTransport::new(cmsg);
            let crunning = serve_directly(res_server.clone(), ctransport, None);
            let creply = crx.recv().await.expect("expected completion response");
            let _ = crunning.waiting().await;
            let body = serde_json::to_string(&creply).unwrap();
            assert!(
                body.contains(expected),
                "completion for {arg_name} under alias demo_util must contain `{expected}`, got: {body}"
            );
        }
    }
    let cache_dir = TempDir::new().unwrap();
    let make_cache = || DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let make_server = || McpServer::new(make_cache(), docs_rs.clone());
    let server = make_server();

    // 1. `demo_util` resolves to canonical `demo-util`, caches under `crates/demo-util/`.
    let item = server
        .lookup_item(get_item_params("demo_util", "Marker"))
        .await
        .expect("demo_util should resolve to demo-util");
    assert!(item.contains("struct Marker"), "got:\n{item}");
    assert!(
        cache_dir
            .path()
            .join("crates/demo-util/0.3.31/docs.json")
            .is_file()
    );
    assert!(!cache_dir.path().join("crates/demo_util").exists());

    // 2. Reading with `demo-util` AND `demo_util` (latest and exact, warm LRU and fresh disk)
    // hits the same cache entry with zero additional HTTP requests.
    take_hits();
    let mut exact_under = get_item_params("demo_util", "Marker");
    exact_under.version = Some("0.3.31".into());
    assert!(
        server
            .lookup_item(exact_under.clone())
            .await
            .unwrap()
            .contains("struct Marker")
    );
    assert!(
        make_server()
            .lookup_item(exact_under)
            .await
            .unwrap()
            .contains("struct Marker")
    );
    assert!(
        make_server()
            .lookup_item(get_item_params("demo-util", "Marker"))
            .await
            .unwrap()
            .contains("struct Marker")
    );
    assert!(
        make_server()
            .lookup_item(get_item_params("demo_util", "Marker"))
            .await
            .unwrap()
            .contains("struct Marker")
    );
    let hit_list = take_hits();
    assert!(
        hit_list.is_empty(),
        "expected cache hits without HTTP, got: {hit_list:?}"
    );

    // 3. Explicit feature variants and offline ambiguity work across alternate spellings.
    let feat_opts = FeatureOptions::new(Some(vec!["alloc".into()]), None, None).unwrap();
    let feat_key = feat_opts.variant_key().unwrap().unwrap();
    write_atomic(
        &cache_dir.path().join(format!(
            "crates/demo-util/0.3.30/variants/{feat_key}/docs.json"
        )),
        &util_docs,
    )
    .unwrap();
    let mut feat_params = get_item_params("demo_util", "Marker");
    feat_params.features = Some(vec!["alloc".into()]);
    assert!(
        make_server()
            .lookup_item(feat_params)
            .await
            .unwrap()
            .contains("demo-util 0.3.30")
    );
    let other_feat = FeatureOptions::new(Some(vec!["std".into()]), None, None)
        .unwrap()
        .variant_key()
        .unwrap()
        .unwrap();
    write_atomic(
        &cache_dir.path().join(format!(
            "crates/demo-util/0.3.30/variants/{other_feat}/docs.json"
        )),
        &util_docs,
    )
    .unwrap();
    let mut ambig_params = get_item_params("demo_util", "Marker");
    ambig_params.version = Some("0.3.30".into());
    let ambig_err = make_server()
        .lookup_item(ambig_params)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        ambig_err.contains("multiple feature variants"),
        "got: {ambig_err}"
    );
    assert!(take_hits().is_empty());

    // 4. `cache_status` and `remove_crate` (exact version and all versions) work across
    // alternate spellings and evict warm in-memory LRU and TTL entries in `shared_cache`.
    let shared_cache = make_cache();
    let status = cache_status(
        &shared_cache,
        CacheStatusParams {
            crates: Some(vec!["demo_util".into()]),
        },
    )
    .await
    .unwrap();
    assert_eq!(status.crates.len(), 1);
    assert_eq!(status.crates[0].name, "demo-util");

    let demo_dash: CrateName = "demo-util".parse().unwrap();
    let v30 = CrateVersion::new("0.3.30".parse().unwrap());
    let v31 = CrateVersion::new("0.3.31".parse().unwrap());
    let slot_30 = CacheSlot::registry(demo_dash.clone(), v30.clone());
    // Warm `shared_cache` with `0.3.30`'s feature variant and `0.3.31`'s automatic docs.
    let _ = shared_cache
        .get_or_load_slot::<CacheError, _, _>(&slot_30, None, Some(&feat_key), false, || async {
            panic!("0.3.30 variant disk hit expected")
        })
        .await
        .unwrap();
    let _ = shared_cache
        .get_or_load::<CacheError, _, _>(&demo_dash, &v31, || async {
            panic!("0.3.31 disk hit expected")
        })
        .await
        .unwrap();
    let removed_one = remove_crate(
        &shared_cache,
        RemoveCrateParams {
            crate_name: "demo_util".into(),
            version: Some("0.3.30".into()),
        },
    )
    .await
    .unwrap();
    assert!(removed_one.starts_with("Removed "), "got: {removed_one}");
    assert!(!cache_dir.path().join("crates/demo-util/0.3.30").exists());
    assert!(
        cache_dir
            .path()
            .join("crates/demo-util/0.3.31/docs.json")
            .is_file()
    );
    // `0.3.30` must be evicted from `shared_cache` LRU while `0.3.31` stays warm in LRU.
    let miss_err = || CacheError::Io {
        path: PathBuf::from("sentinel"),
        source: std::io::Error::other("missed cache"),
    };
    assert!(
        shared_cache
            .get_or_load_slot::<CacheError, _, _>(
                &slot_30,
                None,
                Some(&feat_key),
                false,
                || async { Err(miss_err()) },
            )
            .await
            .is_err(),
        "0.3.30 must be evicted from shared_cache LRU"
    );
    shared_cache
        .get_or_load::<CacheError, _, _>(&demo_dash, &v31, || async {
            panic!("0.3.31 must remain warm in shared_cache LRU")
        })
        .await
        .unwrap();

    // Re-warm `shared_cache`'s version TTL from remaining `0.3.31`, then remove all versions
    // via `demo_util` and verify both LRU and TTL entries are evicted from `shared_cache`.
    let _ = shared_cache
        .resolve_crate::<CacheError, _, _>(&demo_dash, &VersionSpec::Latest, || async {
            panic!("0.3.31 disk hit expected")
        })
        .await
        .unwrap();
    let removed_all = remove_crate(
        &shared_cache,
        RemoveCrateParams {
            crate_name: "demo_util".into(),
            version: None,
        },
    )
    .await
    .unwrap();
    assert!(removed_all.starts_with("Removed "), "got: {removed_all}");
    assert!(!cache_dir.path().join("crates/demo-util").exists());
    assert!(
        shared_cache
            .get_or_load::<CacheError, _, _>(&demo_dash, &v31, || async { Err(miss_err()) })
            .await
            .is_err(),
        "0.3.31 must be evicted from shared_cache LRU"
    );
    assert!(
        shared_cache
            .resolve_crate::<CacheError, _, _>(&demo_dash, &VersionSpec::Latest, || async {
                Err(miss_err())
            })
            .await
            .is_err(),
        "Latest must be evicted from shared_cache versions TTL"
    );

    // 5. Cold `sources::load`, warm cache hit, and `force: true` with `demo-json` all resolve
    // canonically to `demo_json` under `crates/demo_json/`.
    let overview_cache = make_cache();
    let cold_loaded = sources::load(
        &overview_cache,
        &docs_rs,
        &Source::Registry {
            name: "demo-json".parse().unwrap(),
            version: VersionSpec::Latest,
        },
        &LoadOptions::default(),
        None,
    )
    .await
    .expect("cold cache_crate with demo-json must resolve to demo_json");
    assert_eq!(cold_loaded.crate_name.as_str(), "demo_json");
    assert!(!cold_loaded.from_cache);
    assert!(
        cache_dir
            .path()
            .join("crates/demo_json/0.1.0/docs.json")
            .is_file()
    );
    assert!(!cache_dir.path().join("crates/demo-json").exists());

    // Warm `sources::load` with alternate spelling hits the canonical disk cache with zero HTTP.
    take_hits();
    let warm_loaded = sources::load(
        &make_cache(),
        &docs_rs,
        &Source::Registry {
            name: "demo-json".parse().unwrap(),
            version: VersionSpec::Latest,
        },
        &LoadOptions::default(),
        None,
    )
    .await
    .expect("warm cache_crate with demo-json must hit canonical disk cache");
    assert_eq!(warm_loaded.crate_name.as_str(), "demo_json");
    assert!(warm_loaded.from_cache);
    let warm_hits = take_hits();
    assert!(
        warm_hits.is_empty(),
        "warm sources::load must not hit HTTP: {warm_hits:?}"
    );

    // `force: true` bypasses cached version resolution and re-queries the sparse index.
    let forced = sources::load(
        &overview_cache,
        &docs_rs,
        &Source::Registry {
            name: "demo-json".parse().unwrap(),
            version: VersionSpec::Latest,
        },
        &LoadOptions {
            features: FeatureOptions::Auto,
            members: None,
            force: true,
            deadline: None,
        },
        None,
    )
    .await
    .expect("force cache_crate with demo-json must stay canonical");
    assert_eq!(forced.crate_name.as_str(), "demo_json");
    assert!(!forced.from_cache);
    assert!(!cache_dir.path().join("crates/demo-json").exists());
    assert!(
        take_hits().iter().any(|p| p == "/de/mo/demo_json"),
        "force: true must re-query the sparse index"
    );

    // 6. `crate_overview` with `demo-json` resolves to `demo_json`, fetches the mock archive
    // from `/demo_json/demo_json-0.1.0.crate`, and renders the tree offline.
    take_hits();
    let (md, data) = crate_overview(
        &overview_cache,
        &docs_rs,
        CrateOverviewParams {
            crate_name: "demo-json".into(),
            version: None,
            sections: Some(vec![
                OverviewSection::Structure,
                OverviewSection::Features,
                OverviewSection::Tree,
            ]),
            max_depth: None,
            focus: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        },
    )
    .await
    .expect("demo-json overview should resolve to demo_json");
    assert_eq!(data.crate_name, "demo_json");
    assert_eq!(data.version, "0.1.0");
    assert!(md.contains("pub struct Marker"), "got:\n{md}");
    assert!(md.contains("- `default`: std"), "got:\n{md}");
    assert_eq!(data.tree.as_deref(), Some("demo_json 0.1.0"));
    assert!(
        cache_dir
            .path()
            .join("crates/demo_json/0.1.0/source/Cargo.toml")
            .is_file()
    );
    assert!(
        take_hits()
            .iter()
            .any(|p| p == "/demo_json/demo_json-0.1.0.crate")
    );

    // 7. Mixed `-`/`_` package name (`foo-bar_baz`) is not guessed from `foo_bar_baz`
    // (probes only given, all `-`, all `_`: at most 3 requests) and tells caller to pass the
    // exact package name; passing `foo-bar_baz` directly resolves in 1 index request.
    take_hits();
    let mixed_miss = server
        .lookup_item(get_item_params("foo_bar_baz", "Marker"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        mixed_miss.contains("`foo_bar_baz`") && mixed_miss.contains("Cargo.toml"),
        "got: {mixed_miss}"
    );
    let mixed_miss_hits = take_hits();
    assert_eq!(
        mixed_miss_hits.len(),
        2,
        "all-underscore name should probe only given and all-dash: {mixed_miss_hits:?}"
    );
    let mixed = server
        .lookup_item(get_item_params("foo-bar_baz", "Marker"))
        .await
        .expect("exact mixed spelling foo-bar_baz should resolve");
    assert!(mixed.contains("struct Marker"), "got:\n{mixed}");
    assert!(
        cache_dir
            .path()
            .join("crates/foo-bar_baz/0.2.0/docs.json")
            .is_file()
    );

    // 8. Missing crates preserve the original spelling without suggesting already-checked
    // variants, respect the 3-request bound, and non-404 errors stop on the first request.
    take_hits();
    let missing = server
        .lookup_item(get_item_params("no-such_crate", "X"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        missing.contains("`no-such_crate`") && missing.contains("was not found on crates.io"),
        "got: {missing}"
    );
    assert!(
        !missing.contains("try `no-such-crate`"),
        "must not suggest an already-checked spelling: {missing}"
    );
    let missing_hits = take_hits();
    assert_eq!(
        missing_hits.len(),
        3,
        "mixed missing crate should probe given, all `-`, all `_`: {missing_hits:?}"
    );

    let many_err = server
        .lookup_item(get_item_params("a_b_c_d_e_f", "X"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        many_err.contains("`a_b_c_d_e_f`") && many_err.contains("was not found on crates.io"),
        "got: {many_err}"
    );
    let many_hits = take_hits();
    assert!(
        many_hits.len() <= 3,
        "index spelling probes must be bounded at 3, got {}: {many_hits:?}",
        many_hits.len()
    );

    let err_500 = server
        .lookup_item(get_item_params("err_crate", "X"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err_500.contains("500"), "got: {err_500}");
    let err_hits = take_hits();
    assert_eq!(
        err_hits.len(),
        1,
        "HTTP 500 must not probe other spellings: {err_hits:?}"
    );

    // 9. Existing pre-canonical cache entries (mixed case + separator, and legacy casing)
    // have no stored index so their first `latest` read checks crates.io once, stores the index
    // in that dir, and stays offline on later reads; archives still use the canonical index name.
    let legacy_cache = make_cache();
    let legacy_path = cache_dir.path().join("crates/Legacy_Case/0.1.0/docs.json");
    write_atomic(&legacy_path, &minimal_docs("legacy_case")).unwrap();
    let from_dash = make_server()
        .lookup_item(get_item_params("legacy-case", "Marker"))
        .await
        .expect("legacy cached Legacy_Case entry should be found via legacy-case");
    assert!(from_dash.contains("struct Marker"), "got:\n{from_dash}");
    assert_eq!(
        take_hits(),
        vec!["/le/ga/legacy_case"],
        "legacy cache entry without stored index checks crates.io once on first latest read"
    );
    let from_dash_again = make_server()
        .lookup_item(get_item_params("legacy-case", "Marker"))
        .await
        .expect("legacy entry with fresh stored index should stay offline");
    assert_eq!(from_dash_again, from_dash);
    assert!(
        take_hits().is_empty(),
        "legacy hit with fresh stored index must stay offline"
    );
    let legacy_status = cache_status(
        &legacy_cache,
        CacheStatusParams {
            crates: Some(vec!["legacy-case".into()]),
        },
    )
    .await
    .unwrap();
    assert_eq!(legacy_status.crates.len(), 1);
    assert_eq!(legacy_status.crates[0].name, "Legacy_Case");
    // Fetching the source archive for a legacy-cased slot downloads via canonical `legacy_case`.
    let (_, legacy_tree) = crate_overview(
        &legacy_cache,
        &docs_rs,
        CrateOverviewParams {
            crate_name: "legacy-case".into(),
            version: Some("0.1.0".into()),
            sections: Some(vec![OverviewSection::Tree]),
            max_depth: None,
            focus: None,
            source: None,
            member: None,
            features: None,
            no_default_features: None,
            all_features: None,
        },
    )
    .await
    .expect("legacy-cased slot must download archive via canonical name and render tree");
    assert_eq!(legacy_tree.tree.as_deref(), Some("legacy_case 0.1.0"));
    assert!(
        take_hits()
            .iter()
            .any(|p| p == "/legacy_case/legacy_case-0.1.0.crate")
    );
}

#[tokio::test]
async fn cached_workspace_member_path_slot_blocks_sibling_reads_across_tools() {
    use rust_docs_mcp::cache::{CacheSlot, write_atomic};
    use rust_docs_mcp::mcp::McpServer;
    use rust_docs_mcp::overview::{CrateOverviewParams, OverviewSection, crate_overview};

    let ws = TempDir::new().unwrap();
    let write = |rel: &str, body: &str| {
        let path = ws.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"member-x\", \"member-y\"]\nresolver = \"3\"\n",
    );
    write(
        "member-x/Cargo.toml",
        "[package]\nname = \"member-x\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [features]\nfeat_x = []\n",
    );
    write("member-x/src/lib.rs", "pub struct FromX;\n");
    write(
        "member-y/Cargo.toml",
        "[package]\nname = \"member-y\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [features]\nfeat_y = []\n",
    );
    write("member-y/src/lib.rs", "pub struct FromY;\n");

    let cache_dir = TempDir::new().unwrap();
    let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
    let docs_rs = DocsRsClient::new().unwrap();
    let x_dir = ws.path().join("member-x");
    let y_dir = ws.path().join("member-y");

    let path_source = |dir: &Path| SourceParam::Path {
        path: dir.display().to_string(),
        crate_name: None,
    };
    let overview = |crate_name: &str, dir: &Path, sections: Option<Vec<OverviewSection>>| {
        crate_overview(
            &cache,
            &docs_rs,
            CrateOverviewParams {
                crate_name: crate_name.to_owned(),
                version: None,
                sections,
                max_depth: None,
                focus: None,
                source: Some(path_source(dir)),
                member: None,
                features: None,
                no_default_features: None,
                all_features: None,
            },
        )
    };

    // Cache `member-x` with a `crate` override alias to prove sibling isolation holds even
    // when `source.json`'s `crate_name` is an override.
    let loaded_x = sources::load(
        &cache,
        &docs_rs,
        &Source::Path {
            path: x_dir.clone(),
            name: Some("custom-alias".parse().unwrap()),
        },
        &LoadOptions::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(loaded_x.crate_name.as_str(), "custom-alias");

    // Sibling read via `crate_overview` (default sections AND structure-only) must error.
    for sections in [None, Some(vec![OverviewSection::Structure])] {
        let err = overview("member-y", &x_dir, sections)
            .await
            .expect_err("sibling read on member-x path slot must fail");
        assert!(
            err.contains("member-x") && err.contains("member-y"),
            "got: {err}"
        );
    }

    // Sibling read via `get_item` must also error instead of returning FromX under member-y.
    let server = McpServer::new(
        DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY),
        docs_rs.clone(),
    );
    let mut item_params = get_item_params("member-y", "FromX");
    item_params.source = Some(path_source(&x_dir));
    let item_err = server
        .lookup_item(item_params)
        .await
        .expect_err("get_item for sibling on member-x slot must fail")
        .to_string();
    assert!(
        item_err.contains("member-x") && item_err.contains("member-y"),
        "got: {item_err}"
    );

    // Reading `member-x` shows `FromX` and `feat_x`.
    let (_, ov_x) = overview(
        "member-x",
        &x_dir,
        Some(vec![OverviewSection::Structure, OverviewSection::Features]),
    )
    .await
    .unwrap();
    assert!(ov_x.structure.as_deref().unwrap().contains("FromX"));
    assert_eq!(ov_x.features.as_deref(), Some("- `feat_x`"));

    // Caching `member-y` directly and reading it shows `FromY` and `feat_y`.
    sources::load(
        &cache,
        &docs_rs,
        &Source::Path {
            path: y_dir.clone(),
            name: None,
        },
        &LoadOptions::default(),
        None,
    )
    .await
    .unwrap();
    let (_, ov_y) = overview(
        "member-y",
        &y_dir,
        Some(vec![OverviewSection::Structure, OverviewSection::Features]),
    )
    .await
    .unwrap();
    assert!(ov_y.structure.as_deref().unwrap().contains("FromY"));
    assert_eq!(ov_y.features.as_deref(), Some("- `feat_y`"));

    // `cache_status` and `remove_crate` match Path slots across `-`/`_` spellings too.
    let st = cache_status(
        &cache,
        CacheStatusParams {
            crates: Some(vec!["member_y".into()]),
        },
    )
    .await
    .unwrap();
    assert!(
        st.entries.iter().any(|e| e.name == "member-y"),
        "got: {:?}",
        st.entries
    );
    let rem = remove_crate(
        &cache,
        RemoveCrateParams {
            crate_name: "member_y".into(),
            version: None,
        },
    )
    .await
    .unwrap();
    assert!(rem.starts_with("Removed "), "got: {rem}");

    // Building an explicit member into `x_dir`'s targeted slot must keep `package_name`
    // in `source.json` so root sibling reads (`member-y`) remain rejected.
    sources::load(
        &cache,
        &docs_rs,
        &Source::Path {
            path: x_dir.clone(),
            name: Some("custom-alias".parse().unwrap()),
        },
        &LoadOptions {
            features: FeatureOptions::Auto,
            members: Some(vec!["member-x".into()]),
            force: false,
            deadline: None,
        },
        None,
    )
    .await
    .unwrap();
    let err_after_members = overview("member-y", &x_dir, None)
        .await
        .expect_err("member-y must stay rejected after members build on x_dir slot");
    assert!(
        err_after_members.contains("member-x") && err_after_members.contains("member-y"),
        "got: {err_after_members}"
    );

    // Single-package local crate built via `sources::load` records `package_name` and `lib_name`
    // in `source.json`: reading by custom lib name heals legacy `metadata.json` lacking
    // `package_name`, caches `package_name` so later reads stay offline, and rejects unrelated names.
    let solo = TempDir::new().unwrap();
    fs::create_dir_all(solo.path().join("src")).unwrap();
    fs::write(
        solo.path().join("Cargo.toml"),
        "[package]\nname = \"solo-crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
         [lib]\nname = \"solo_custom\"\n[features]\nfeat_a = []\n",
    )
    .unwrap();
    fs::write(solo.path().join("src/lib.rs"), "pub struct Solo;\n").unwrap();
    sources::load(
        &cache,
        &docs_rs,
        &Source::Path {
            path: solo.path().to_path_buf(),
            name: None,
        },
        &LoadOptions::default(),
        None,
    )
    .await
    .unwrap();
    let solo_canon = fs::canonicalize(solo.path()).unwrap();
    let solo_slot = CacheSlot::path(&solo_canon);
    write_atomic(
        &cache.slot_dir(&solo_slot).join("metadata.json"),
        br#"{"features":"- `stale_legacy`","deps":"*(none)*","tree":"solo-crate 0.1.0"}"#,
    )
    .unwrap();
    let (_, solo_ov) = overview(
        "solo_custom",
        solo.path(),
        Some(vec![OverviewSection::Features]),
    )
    .await
    .expect("custom lib name reads and heals legacy metadata.json");
    assert_eq!(solo_ov.features.as_deref(), Some("- `feat_a`"));
    let err_unrelated = overview(
        "anything_else",
        solo.path(),
        Some(vec![OverviewSection::Features]),
    )
    .await
    .expect_err("unrelated crate name must be rejected on single-package path slot");
    assert!(
        err_unrelated.contains("solo-crate") && err_unrelated.contains("anything_else"),
        "got: {err_unrelated}"
    );
    fs::write(solo.path().join("Cargo.toml"), "invalid = [").unwrap();
    let (_, solo_cached) = overview(
        "solo_custom",
        solo.path(),
        Some(vec![OverviewSection::Features]),
    )
    .await
    .expect("healed metadata.json with package_name must not re-run cargo metadata");
    assert_eq!(solo_cached.features.as_deref(), Some("- `feat_a`"));
}
