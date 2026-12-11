//! Compact crate overview: rustdoc module tree, features, direct dependencies,
//! and local `cargo metadata` dependency trees.

use crate::cache::{self, CacheError, CacheSlot, DocsCache};
use crate::cache_tools::{self, SourceParam};
use crate::docs_rs::{DocsRsClient, SourceError};
use crate::domain::{CrateName, CrateVersion, ItemPath, VersionSpec};
use crate::query;
use crate::rustdoc::{Crate, Item, ItemId, ItemKind, Lenient, Visibility};
use crate::sources::{self, CrateMetadata as SourceCrateMeta, Source};
use reqwest::StatusCode;
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{Display, Write as _};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;
use tokio::process::Command;
use tokio::sync::OnceCell;

static HTTP_CLIENT: OnceCell<reqwest::Client> = OnceCell::const_new();

/// Sections that [`crate_overview`] can include in its Markdown output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(rename_all = "snake_case")]
pub enum OverviewSection {
    /// Indented module, item, and impl tree from rustdoc JSON.
    Structure,
    /// Cargo features declared by the crate.
    Features,
    /// Direct dependencies of the crate.
    Deps,
    /// Transitive dependency tree (available for local crate sources).
    Tree,
}

/// Wire parameters for the `crate_overview` tool.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CrateOverviewParams {
    /// Crate name (for example `"clap"` or `"serde"`).
    #[serde(rename = "crate")]
    pub crate_name: String,
    /// Exact version (`"4.6.10"`), semver requirement (`"^4"`), or `"latest"` (default: `"latest"`).
    pub version: Option<String>,
    /// Sections to include (`"structure"`, `"features"`, `"deps"`, `"tree"`). Defaults to `["structure", "features", "deps"]`.
    pub sections: Option<Vec<OverviewSection>>,
    /// Maximum nesting depth for `structure` (`0` = root only). Unlimited when omitted.
    pub max_depth: Option<usize>,
    /// Optional module or item path to focus `structure` on (for example `"builder"` or `"clap::builder"`).
    pub focus: Option<String>,
    /// Optional explicit source (`registry`, `git`, or `path`) to inspect cached Git or Path entries.
    #[serde(default)]
    pub source: Option<SourceParam>,
    /// Optional workspace member name when inspecting a multi-crate Git or Path workspace.
    #[serde(default)]
    pub member: Option<String>,
}

/// Structured JSON output payload for the `crate_overview` MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct CrateOverviewOutput {
    /// Crate name.
    #[serde(rename = "crate")]
    pub crate_name: String,
    /// Resolved crate version.
    pub version: String,
    /// Indented module, item, and impl tree when `structure` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structure: Option<String>,
    /// Cargo features summary when `features` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<String>,
    /// Direct dependencies summary when `deps` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deps: Option<String>,
    /// Transitive dependency tree when `tree` was requested and local source was available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
}

/// Builds a compact Markdown overview for a crate according to `params`.
///
/// # Errors
///
/// Returns an error message if input validation, version resolution, rustdoc
/// loading, focus lookup, or metadata retrieval fails.
pub async fn crate_overview(
    cache: &DocsCache,
    source: &DocsRsClient,
    params: CrateOverviewParams,
) -> Result<String, String> {
    crate_overview_structured(cache, source, params)
        .await
        .map(|(markdown, _)| markdown)
}

/// Builds both compact Markdown and structured [`CrateOverviewOutput`] for `params`.
///
/// # Errors
///
/// Returns an error message if input validation, version resolution, rustdoc
/// loading, focus lookup, or metadata retrieval fails.
pub async fn crate_overview_structured(
    cache: &DocsCache,
    source: &DocsRsClient,
    params: CrateOverviewParams,
) -> Result<(String, CrateOverviewOutput), String> {
    let name: CrateName = params.crate_name.parse().map_err(err)?;
    if let Some(m) = params.member.as_deref() {
        cache::validate_member_name(m).map_err(err)?;
    }
    let focus: Option<ItemPath> = params
        .focus
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(err)?;
    let explicit = params
        .source
        .map(cache_tools::parse_source_param)
        .transpose()
        .map_err(err)?;

    let (name, slot, member, ver, is_registry) = match explicit {
        Some(
            ref src @ (Source::Git {
                url: _,
                reference: _,
                name: _,
            }
            | Source::Path { path: _, name: _ }),
        ) => {
            let (slot, member, ver) =
                sources::resolve_cached_source(cache, src, &name, params.member.as_deref())
                    .map_err(err)?;
            (name, slot, member, ver, false)
        }
        Some(Source::Registry {
            name: reg_name,
            version: reg_spec,
        }) => {
            let ver = cache
                .resolve_version(&reg_name, &reg_spec, || async {
                    source
                        .resolve_version(&reg_name, &reg_spec)
                        .await
                        .map_err(LoadErr::from)
                })
                .await
                .map_err(err)?;
            let slot = CacheSlot::registry(reg_name.clone(), ver.clone());
            (reg_name, slot, None, ver, true)
        }
        None => {
            let spec: VersionSpec = params
                .version
                .as_deref()
                .map_or(Ok(VersionSpec::Latest), str::parse)
                .map_err(err)?;
            let ver = cache
                .resolve_version(&name, &spec, || async {
                    source
                        .resolve_version(&name, &spec)
                        .await
                        .map_err(LoadErr::from)
                })
                .await
                .map_err(err)?;
            let slot = CacheSlot::registry(name.clone(), ver.clone());
            (name, slot, None, ver, true)
        }
    };

    let defaults = [
        OverviewSection::Structure,
        OverviewSection::Features,
        OverviewSection::Deps,
    ];
    let sections = params.sections.as_deref().unwrap_or(&defaults);
    let mut out = format!("# {name} {ver}\n");
    let mut structure_out = None;
    let mut features_out = None;
    let mut deps_out = None;
    let mut tree_out = None;

    if sections.contains(&OverviewSection::Structure) {
        let krate = if is_registry {
            cache
                .get_or_load(&name, &ver, || async {
                    source
                        .fetch_rustdoc_json(&name, &ver)
                        .await
                        .map_err(LoadErr::from)
                })
                .await
                .map_err(err)?
        } else {
            cache
                .get_cached_slot(&slot, member.as_deref(), None)
                .await
                .ok_or_else(|| {
                    format!(
                        "cached docs not found for `{name}` in requested source; call `cache_crate` first"
                    )
                })?
        };
        let tree = render_structure(&krate, &name, &ver, focus.as_ref(), params.max_depth)?;
        let _ = writeln!(out, "\n## Structure\n\n```text\n{tree}\n```");
        structure_out = Some(tree);
    }

    if sections
        .iter()
        .any(|s| !matches!(s, OverviewSection::Structure))
    {
        let meta = load_metadata(cache, &slot, &name, &ver, is_registry).await?;
        if sections.contains(&OverviewSection::Features) {
            let _ = writeln!(out, "\n## Features\n\n{}", meta.features);
            features_out = Some(meta.features);
        }
        if sections.contains(&OverviewSection::Deps) {
            let _ = writeln!(out, "\n## Dependencies\n\n{}", meta.deps);
            deps_out = Some(meta.deps);
        }
        if sections.contains(&OverviewSection::Tree) {
            let body = meta.tree.as_deref().map_or_else(
                || "*Unavailable for docs.rs-only crates without local source; use `deps` for direct dependencies.*".to_owned(),
                |t| format!("```text\n{t}\n```"),
            );
            let _ = writeln!(out, "\n## Dependency Tree\n\n{body}");
            tree_out = meta.tree;
        }
    }
    let data = CrateOverviewOutput {
        crate_name: name.as_str().to_owned(),
        version: ver.to_string(),
        structure: structure_out,
        features: features_out,
        deps: deps_out,
        tree: tree_out,
    };
    Ok((out.trim_end().to_owned(), data))
}

/// Renders the indented module, item, and impl tree for `krate`.
///
/// # Errors
///
/// Returns an error message if `focus` does not resolve or the crate root item
/// is absent from `krate.index`.
pub fn render_structure(
    krate: &Crate,
    crate_name: &CrateName,
    version: &CrateVersion,
    focus: Option<&ItemPath>,
    max_depth: Option<usize>,
) -> Result<String, String> {
    let (start, label) = match focus {
        Some(path) => {
            let r = query::resolve_item(krate, crate_name, version, path).map_err(err)?;
            (r.item, Some(r.path))
        }
        None => (
            krate.index.get(&krate.root).ok_or_else(|| {
                format!("crate `{crate_name}` {version} rustdoc JSON is missing its root module")
            })?,
            None,
        ),
    };
    let mut ctx = StructureCtx {
        krate,
        max_depth,
        visited: HashSet::new(),
        out: String::new(),
    };
    ctx.write_node(start, label.as_deref(), 0);
    Ok(ctx.out.trim_end().to_owned())
}

#[derive(Debug, Error)]
enum LoadErr {
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error(transparent)]
    Source(#[from] SourceError),
}

struct StructureCtx<'a> {
    krate: &'a Crate,
    max_depth: Option<usize>,
    visited: HashSet<ItemId>,
    out: String,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LocalMetadataState {
    #[default]
    NotTried,
    Unavailable,
}

enum DiskMetadata {
    Ready(CrateMetadata),
    Missing { local_state: LocalMetadataState },
}

#[derive(Debug, Serialize, Deserialize)]
struct CrateMetadata {
    features: String,
    deps: String,
    tree: Option<String>,
    #[serde(default)]
    local_metadata: LocalMetadataState,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DepKind {
    Normal,
    Build,
    Dev,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawDep {
    name: String,
    req: String,
    kind: Option<String>,
    rename: Option<String>,
    package: Option<String>,
    optional: bool,
    #[serde(default = "default_true", alias = "uses_default_features")]
    default_features: bool,
    features: Vec<String>,
    target: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SparseRecord {
    vers: String,
    deps: Vec<RawDep>,
    features: BTreeMap<String, Vec<String>>,
    features2: BTreeMap<String, Vec<String>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CargoMetadata {
    packages: Vec<CargoPackage>,
    workspace_members: Vec<String>,
    resolve: Option<CargoResolve>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CargoPackage {
    id: String,
    name: String,
    version: String,
    dependencies: Vec<RawDep>,
    features: BTreeMap<String, Vec<String>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CargoResolve {
    nodes: Vec<CargoNode>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CargoNode {
    id: String,
    deps: Vec<CargoNodeDep>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CargoNodeDep {
    pkg: String,
    dep_kinds: Vec<CargoDepKind>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CargoDepKind {
    kind: Option<String>,
}

struct TreeCtx<'a> {
    pkgs: HashMap<&'a str, &'a CargoPackage>,
    nodes: HashMap<&'a str, &'a CargoNode>,
    ancestors: HashSet<&'a str>,
    expanded: HashSet<&'a str>,
    out: String,
}

fn default_true() -> bool {
    true
}

fn err(e: impl Display) -> String {
    e.to_string()
}

impl DepKind {
    fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("build") => Self::Build,
            Some("dev") => Self::Dev,
            _ => Self::Normal,
        }
    }

    fn from_cargo(kinds: &[CargoDepKind]) -> Self {
        if kinds.is_empty() || kinds.iter().any(|k| k.kind.is_none()) {
            Self::Normal
        } else if kinds.iter().any(|k| k.kind.as_deref() == Some("build")) {
            Self::Build
        } else {
            Self::Dev
        }
    }

    fn tag(self) -> Option<&'static str> {
        match self {
            Self::Normal => None,
            Self::Build => Some("build"),
            Self::Dev => Some("dev"),
        }
    }
}

impl<'a> StructureCtx<'a> {
    fn write_node(&mut self, item: &'a Item, label_override: Option<&str>, depth: usize) {
        let indent = "  ".repeat(depth);
        let vis = match &item.visibility {
            Lenient::Known(Visibility::Public) => Cow::Borrowed("pub "),
            Lenient::Known(Visibility::Crate) => Cow::Borrowed("pub(crate) "),
            Lenient::Known(Visibility::Restricted { path }) => {
                Cow::Owned(format!("pub(in {path}) "))
            }
            Lenient::Known(Visibility::Default) | Lenient::Unknown => Cow::Borrowed(""),
        };
        let label = label_override.or(item.name.as_deref()).unwrap_or("_");
        let at_limit = self.max_depth.is_some_and(|limit| depth >= limit);

        match &item.inner {
            ItemKind::Module(m) => {
                let count = m
                    .items
                    .iter()
                    .filter(|id| self.krate.index.contains_key(id))
                    .count();
                let _ = if at_limit && count > 0 {
                    writeln!(self.out, "{indent}{vis}mod {label} ({count} items)")
                } else {
                    writeln!(self.out, "{indent}{vis}mod {label}")
                };
                if !at_limit && self.visited.insert(item.id) {
                    self.write_children(&m.items, depth + 1);
                }
            }
            ItemKind::Use(u) => {
                let _ = write!(self.out, "{indent}{vis}use {}", u.source);
                if u.is_glob {
                    self.out.push_str("::*");
                } else if u.source != u.name && !u.source.ends_with(&format!("::{}", u.name)) {
                    let _ = write!(self.out, " as {}", u.name);
                }
                self.out.push('\n');
                if u.is_glob
                    && !at_limit
                    && let Some(tid) = u.id
                    && let Some(ItemKind::Module(m)) = self.krate.index.get(&tid).map(|i| &i.inner)
                    && self.visited.insert(tid)
                {
                    self.write_children(&m.items, depth + 1);
                }
            }
            ItemKind::Trait(tr) => {
                let _ = writeln!(self.out, "{indent}{vis}trait {label}");
                if !at_limit {
                    let names: Vec<_> = tr
                        .items
                        .iter()
                        .filter_map(|id| self.krate.index.get(id)?.name.as_deref())
                        .collect();
                    if !names.is_empty() {
                        let _ = writeln!(self.out, "{indent}  items: {}", names.join(", "));
                    }
                }
            }
            ItemKind::ExternCrate(ec) => {
                let _ = write!(self.out, "{indent}{vis}extern crate {}", ec.name);
                if let Some(a) = &ec.rename {
                    let _ = write!(self.out, " as {a}");
                }
                self.out.push('\n');
            }
            ItemKind::Struct(_)
            | ItemKind::Enum(_)
            | ItemKind::Union(_)
            | ItemKind::Primitive(_)
            | ItemKind::StructField(_)
            | ItemKind::Variant(_)
            | ItemKind::Function(_)
            | ItemKind::TraitAlias(_)
            | ItemKind::Impl(_)
            | ItemKind::TypeAlias(_)
            | ItemKind::Constant(_)
            | ItemKind::Static(_)
            | ItemKind::Macro(_)
            | ItemKind::ProcMacro(_)
            | ItemKind::AssocConst(_)
            | ItemKind::AssocType(_)
            | ItemKind::ExternType
            | ItemKind::Unknown { tag: _ } => {
                let _ = writeln!(self.out, "{indent}{vis}{} {label}", item.kind_tag());
                if !at_limit {
                    self.write_impls(item.inner.impls(), depth + 1);
                }
            }
        }
    }

    fn write_children(&mut self, ids: &'a [ItemId], depth: usize) {
        for child in ids.iter().filter_map(|id| self.krate.index.get(id)) {
            self.write_node(child, None, depth);
        }
    }

    fn write_impls(&mut self, impl_ids: &[ItemId], depth: usize) {
        let (mut inherent, mut traits, mut seen) = (Vec::new(), Vec::new(), HashSet::new());
        for item in impl_ids.iter().filter_map(|id| self.krate.index.get(id)) {
            let ItemKind::Impl(imp) = &item.inner else {
                continue;
            };
            match &imp.trait_path {
                Some(tr)
                    if !imp.is_synthetic && imp.blanket_impl.is_none() && !tr.path.is_empty() =>
                {
                    if seen.insert(tr.path.as_str()) {
                        traits.push(tr.path.as_str());
                    }
                }
                Some(_) => {}
                None => inherent.extend(
                    imp.items
                        .iter()
                        .filter_map(|id| self.krate.index.get(id)?.name.as_deref()),
                ),
            }
        }
        let indent = "  ".repeat(depth);
        if !inherent.is_empty() {
            let _ = writeln!(self.out, "{indent}impl: {}", inherent.join(", "));
        }
        if !traits.is_empty() {
            traits.sort_unstable();
            let _ = writeln!(self.out, "{indent}impl traits: {}", traits.join(", "));
        }
    }
}

const SPARSE_INDEX_BASE_URL: &str = "https://index.crates.io";

async fn load_metadata(
    cache: &DocsCache,
    slot: &CacheSlot,
    name: &CrateName,
    version: &CrateVersion,
    is_registry: bool,
) -> Result<CrateMetadata, String> {
    load_metadata_with_index_base(
        cache,
        slot,
        name,
        version,
        is_registry,
        SPARSE_INDEX_BASE_URL,
    )
    .await
}

async fn load_metadata_with_index_base(
    cache: &DocsCache,
    slot: &CacheSlot,
    name: &CrateName,
    version: &CrateVersion,
    is_registry: bool,
    index_base_url: &str,
) -> Result<CrateMetadata, String> {
    let crate_dir = cache.slot_dir(slot);
    let meta_path = crate_dir.join("metadata.json");

    let local_state = match load_disk_metadata(&crate_dir, name, version, is_registry).await? {
        DiskMetadata::Ready(meta) => return Ok(meta),
        DiskMetadata::Missing { local_state } => local_state,
    };
    if !is_registry {
        return Err(format!(
            "local source metadata unavailable for `{name}` {version}"
        ));
    }

    let client = HTTP_CLIENT
        .get_or_try_init(|| async {
            reqwest::Client::builder()
                .user_agent(concat!(
                    env!("CARGO_PKG_NAME"),
                    "/",
                    env!("CARGO_PKG_VERSION")
                ))
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(60))
                .build()
        })
        .await
        .map_err(err)?;
    let url = format!("{index_base_url}/{}", name.sparse_index_path());
    let resp = client.get(&url).send().await.map_err(err)?;
    let body = match resp.status() {
        StatusCode::NOT_FOUND => return Err(format!("crate `{name}` was not found on crates.io")),
        s if s.is_success() => {
            String::from_utf8_lossy(&resp.bytes().await.map_err(err)?).into_owned()
        }
        s => return Err(format!("HTTP request to `{url}` returned status {s}")),
    };
    let mut meta = parse_sparse_index_metadata(&body, name, version)?;
    meta.local_metadata = local_state;
    let bytes = serde_json::to_vec(&meta).map_err(err)?;
    tokio::task::spawn_blocking(move || cache::write_atomic(&meta_path, &bytes))
        .await
        .map_err(err)?
        .map_err(err)?;
    Ok(meta)
}

async fn load_disk_metadata(
    crate_dir: &Path,
    name: &CrateName,
    version: &CrateVersion,
    is_registry: bool,
) -> Result<DiskMetadata, String> {
    let dir = crate_dir.to_path_buf();
    let (cached, manifest) =
        tokio::task::spawn_blocking(move || -> (Option<CrateMetadata>, Option<PathBuf>) {
            let cached = fs::read(dir.join("metadata.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<CrateMetadata>(&b).ok());
            // Registry slots cached via `cache_crate` use the crates.io sparse index directly
            // so we never touch `$CARGO_HOME/registry/src` or fail on missing dev-dependencies.
            let manifest = if is_registry {
                let fallback = dir.join("source").join("Cargo.toml");
                (!dir.join("source.json").is_file() && fallback.is_file()).then_some(fallback)
            } else {
                sources::read_json::<SourceCrateMeta>(&dir.join("source.json"))
                    .and_then(|m| m.source_path)
                    .map(|p| if p.is_file() { p } else { p.join("Cargo.toml") })
                    .filter(|p| p.is_file())
                    .or_else(|| {
                        let fallback = dir.join("source").join("Cargo.toml");
                        fallback.is_file().then_some(fallback)
                    })
            };
            (cached, manifest)
        })
        .await
        .map_err(err)?;

    let has_local = manifest.is_some();
    if let Some(cached) = cached
        && (!has_local
            || cached.tree.is_some()
            || cached.local_metadata == LocalMetadataState::Unavailable)
    {
        return Ok(DiskMetadata::Ready(cached));
    }
    let Some(manifest) = manifest else {
        return Ok(DiskMetadata::Missing {
            local_state: LocalMetadataState::NotTried,
        });
    };

    // Never write a `Cargo.lock` into the source tree: use `--locked` when a lockfile already
    // exists, or run `cargo metadata` against a temporary copy of the source tree otherwise.
    let manifest_dir = manifest
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let has_lockfile = manifest_dir.join("Cargo.lock").is_file();
    let (_tmp_copy, run_manifest) = if has_lockfile {
        (None, manifest)
    } else {
        let src_dir = manifest_dir.clone();
        let copy_res = tokio::task::spawn_blocking(move || -> Result<tempfile::TempDir, String> {
            let tmp = tempfile::tempdir().map_err(err)?;
            copy_source_for_metadata(&src_dir, &src_dir, tmp.path()).map_err(err)?;
            Ok(tmp)
        })
        .await
        .map_err(err)?;
        match copy_res {
            Ok(tmp) => {
                let path = tmp.path().join("Cargo.toml");
                (Some(tmp), path)
            }
            Err(_) if is_registry => {
                return Ok(DiskMetadata::Missing {
                    local_state: LocalMetadataState::Unavailable,
                });
            }
            Err(e) => return Err(e),
        }
    };

    let mut cmd = Command::new("cargo");
    cmd.args(["metadata", "--format-version", "1", "--offline"]);
    if has_lockfile {
        cmd.arg("--locked");
    }
    cmd.arg("--manifest-path")
        .arg(&run_manifest)
        .env("CARGO_TERM_COLOR", "never");
    sources::sanitize_cargo_env(&mut cmd);
    let out = match sources::run_cmd(cmd, Duration::from_secs(60), "cargo metadata").await {
        Ok(out) => out,
        Err(_) if is_registry => {
            return Ok(DiskMetadata::Missing {
                local_state: LocalMetadataState::Unavailable,
            });
        }
        Err(e) => return Err(err(e)),
    };
    if !out.status.success() {
        if is_registry {
            return Ok(DiskMetadata::Missing {
                local_state: LocalMetadataState::Unavailable,
            });
        }
        return Err(format!(
            "`cargo metadata` failed (exit {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let meta = match extract_cargo_metadata(&out.stdout, name, version) {
        Ok(meta) => meta,
        Err(_) if is_registry => {
            return Ok(DiskMetadata::Missing {
                local_state: LocalMetadataState::Unavailable,
            });
        }
        Err(e) => return Err(e),
    };
    let bytes = serde_json::to_vec(&meta).map_err(err)?;
    let meta_path = crate_dir.join("metadata.json");
    tokio::task::spawn_blocking(move || cache::write_atomic(&meta_path, &bytes))
        .await
        .map_err(err)?
        .map_err(err)?;
    Ok(DiskMetadata::Ready(meta))
}

fn copy_source_for_metadata(root: &Path, src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        if path == root.join("target") || path == root.join(".git") {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_source_for_metadata(root, &path, &target)?;
        } else if ft.is_file() {
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

fn parse_sparse_index_metadata(
    body: &str,
    crate_name: &CrateName,
    version: &CrateVersion,
) -> Result<CrateMetadata, String> {
    let target = version.to_string();
    let rec = body
        .lines()
        .filter_map(|l| serde_json::from_str::<SparseRecord>(l).ok())
        .find(|r| r.vers == target)
        .ok_or_else(|| {
            format!("metadata for `{crate_name}` {version} not found in crates.io index")
        })?;
    let mut features = rec.features;
    features.extend(rec.features2);
    Ok(CrateMetadata {
        features: format_features(&features),
        deps: format_deps(&rec.deps, &HashMap::new()),
        tree: None,
        local_metadata: LocalMetadataState::NotTried,
    })
}

fn extract_cargo_metadata(
    json_bytes: &[u8],
    crate_name: &CrateName,
    version: &CrateVersion,
) -> Result<CrateMetadata, String> {
    let meta: CargoMetadata = serde_json::from_slice(json_bytes).map_err(err)?;
    let (name, ver) = (crate_name.as_str(), version.to_string());
    let ws: HashSet<&str> = meta.workspace_members.iter().map(String::as_str).collect();
    let selected = meta
        .packages
        .iter()
        .filter(|p| p.name == name)
        .max_by_key(|p| (p.version == ver, ws.contains(p.id.as_str())))
        .ok_or_else(|| format!("package `{crate_name}` not found in `cargo metadata`"))?;

    let pkgs: HashMap<&str, &CargoPackage> =
        meta.packages.iter().map(|p| (p.id.as_str(), p)).collect();
    let nodes: HashMap<&str, &CargoNode> = meta
        .resolve
        .as_ref()
        .map(|r| r.nodes.iter().map(|n| (n.id.as_str(), n)).collect())
        .unwrap_or_default();
    let resolved: HashMap<&str, &str> = nodes
        .get(selected.id.as_str())
        .into_iter()
        .flat_map(|n| &n.deps)
        .filter_map(|e| {
            pkgs.get(e.pkg.as_str())
                .map(|p| (p.name.as_str(), p.version.as_str()))
        })
        .collect();

    let tree = meta.resolve.as_ref().map(|_| {
        let mut ctx = TreeCtx {
            pkgs,
            nodes,
            ancestors: HashSet::new(),
            expanded: HashSet::new(),
            out: String::new(),
        };
        ctx.write_tree(selected.id.as_str(), 0, DepKind::Normal);
        ctx.out.trim_end().to_owned()
    });
    Ok(CrateMetadata {
        features: format_features(&selected.features),
        deps: format_deps(&selected.dependencies, &resolved),
        tree,
        local_metadata: LocalMetadataState::NotTried,
    })
}

impl<'a> TreeCtx<'a> {
    fn write_tree(&mut self, pkg_id: &'a str, depth: usize, kind: DepKind) {
        let Some(pkg) = self.pkgs.get(pkg_id).copied() else {
            return;
        };
        let mut edges = Vec::new();
        for e in self.nodes.get(pkg_id).into_iter().flat_map(|n| &n.deps) {
            let Some(dep) = self.pkgs.get(e.pkg.as_str()) else {
                continue;
            };
            let ek = DepKind::from_cargo(&e.dep_kinds);
            if depth == 0 || ek != DepKind::Dev {
                edges.push((ek, dep.name.as_str(), dep.version.as_str(), dep.id.as_str()));
            }
        }
        edges.sort_unstable();
        edges.dedup_by(|a, b| a.0 == b.0 && a.3 == b.3);

        let _ = write!(
            self.out,
            "{}{} {}",
            "  ".repeat(depth),
            pkg.name,
            pkg.version
        );
        if let Some(tag) = kind.tag() {
            let _ = write!(self.out, " [{tag}]");
        }
        if !edges.is_empty() && (self.ancestors.contains(pkg_id) || !self.expanded.insert(pkg_id)) {
            self.out.push_str(" (*)\n");
            return;
        }
        self.out.push('\n');
        self.ancestors.insert(pkg_id);
        for (ck, _, _, cid) in edges {
            self.write_tree(cid, depth + 1, ck);
        }
        self.ancestors.remove(pkg_id);
    }
}

fn format_features(features: &BTreeMap<String, Vec<String>>) -> String {
    if features.is_empty() {
        return "*(none)*".to_owned();
    }
    let mut out = String::new();
    for (name, vals) in features
        .get_key_value("default")
        .into_iter()
        .chain(features.iter().filter(|(k, _)| k.as_str() != "default"))
    {
        let _ = if vals.is_empty() {
            writeln!(out, "- `{name}`")
        } else {
            writeln!(out, "- `{name}`: {}", vals.join(", "))
        };
    }
    out.trim_end().to_owned()
}

fn format_deps(raw_deps: &[RawDep], resolved: &HashMap<&str, &str>) -> String {
    if raw_deps.is_empty() {
        return "*(none)*".to_owned();
    }
    let mut rows: Vec<_> = raw_deps
        .iter()
        .map(|d| {
            let (name, rename) = d
                .package
                .as_deref()
                .map_or((d.name.as_str(), d.rename.as_deref()), |p| {
                    (p, Some(d.name.as_str()))
                });
            (DepKind::parse(d.kind.as_deref()), name, rename, d)
        })
        .collect();
    rows.sort_by_key(|(k, name, rename, d)| (*k, *name, *rename, d.target.as_deref()));

    let mut out = String::new();
    for (kind, name, rename, d) in rows {
        let _ = write!(out, "- `{name}`");
        if let Some(r) = rename {
            let _ = write!(out, " (as `{r}`)");
        }
        let _ = write!(out, " `{}`", d.req);
        if let Some(v) = resolved.get(name) {
            let _ = write!(out, " -> `{v}`");
        }
        let tags: Vec<Cow<'_, str>> = [
            kind.tag().map(Cow::Borrowed),
            d.optional.then_some(Cow::Borrowed("optional")),
            (!d.default_features).then_some(Cow::Borrowed("no-default-features")),
            (!d.features.is_empty())
                .then(|| Cow::Owned(format!("features: {}", d.features.join(", ")))),
            d.target
                .as_ref()
                .map(|t| Cow::Owned(format!("target: {t}"))),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !tags.is_empty() {
            let _ = write!(out, " [{}]", tags.join(", "));
        }
        out.push('\n');
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sparse_index_merges_features2_and_normalizes_renamed_deps() {
        let index = r#"{"name":"clap","vers":"4.6.7","deps":[{"name":"clap_builder","req":"=4.6.7","features":[],"optional":false,"default_features":false,"target":null,"kind":"normal"},{"name":"clap_derive","req":"=4.6.7","features":["wrap"],"optional":true,"default_features":true,"target":null,"kind":"normal"},{"name":"wasm-bindgen-lib","req":"^0.2","features":[],"optional":false,"default_features":true,"target":"cfg(target_arch = \"wasm32\")","kind":"dev","package":"wasm-bindgen"}],"features":{"default":["std"],"std":["clap_builder/std"]},"features2":{"derive":["dep:clap_derive"],"empty":[]}}"#;
        let name: CrateName = "clap".parse().unwrap();
        let ver = CrateVersion::new("4.6.7".parse().unwrap());

        let meta = parse_sparse_index_metadata(index, &name, &ver).unwrap();
        assert!(meta.tree.is_none());
        assert!(meta.features.starts_with("- `default`: std\n"));
        assert!(meta.features.contains("- `derive`: dep:clap_derive"));
        assert!(meta.features.contains("- `empty`"));
        assert!(!meta.features.contains("- `empty`:"));

        assert!(
            meta.deps
                .contains("- `clap_builder` `=4.6.7` [no-default-features]")
        );
        assert!(
            meta.deps
                .contains("- `clap_derive` `=4.6.7` [optional, features: wrap]")
        );
        assert!(meta.deps.contains(
            "- `wasm-bindgen` (as `wasm-bindgen-lib`) `^0.2` [dev, target: cfg(target_arch = \"wasm32\")]"
        ));

        let missing_ver = CrateVersion::new("9.9.9".parse().unwrap());
        let err = parse_sparse_index_metadata(index, &name, &missing_ver).unwrap_err();
        assert!(err.contains("not found in crates.io index"), "got: {err}");
    }

    #[test]
    fn extract_cargo_metadata_dedups_diamond_and_guards_dev_cycles() {
        let json = br#"{
            "packages": [
                {
                    "id": "app#0.1.0",
                    "name": "app",
                    "version": "0.1.0",
                    "dependencies": [
                        {"name": "a", "req": "^0.1", "kind": null, "optional": false, "uses_default_features": true, "features": []},
                        {"name": "b", "req": "^0.1", "kind": null, "optional": false, "uses_default_features": true, "features": []},
                        {"name": "dev-cycle", "req": "^0.1", "kind": "dev", "optional": false, "uses_default_features": true, "features": []}
                    ],
                    "features": {"default": ["feat_a"], "feat_a": []}
                },
                {"id": "a#0.1.0", "name": "a", "version": "0.1.0", "dependencies": [], "features": {}},
                {"id": "b#0.1.0", "name": "b", "version": "0.1.0", "dependencies": [], "features": {}},
                {"id": "shared#0.1.0", "name": "shared", "version": "0.1.0", "dependencies": [], "features": {}},
                {"id": "leaf#0.1.0", "name": "leaf", "version": "0.1.0", "dependencies": [], "features": {}},
                {"id": "dev-cycle#0.1.0", "name": "dev-cycle", "version": "0.1.0", "dependencies": [], "features": {}}
            ],
            "workspace_members": ["app#0.1.0"],
            "resolve": {
                "nodes": [
                    {
                        "id": "app#0.1.0",
                        "deps": [
                            {"pkg": "a#0.1.0", "dep_kinds": [{"kind": null}]},
                            {"pkg": "b#0.1.0", "dep_kinds": [{"kind": null}]},
                            {"pkg": "dev-cycle#0.1.0", "dep_kinds": [{"kind": "dev"}]}
                        ]
                    },
                    {"id": "a#0.1.0", "deps": [{"pkg": "shared#0.1.0", "dep_kinds": [{"kind": null}]}]},
                    {"id": "b#0.1.0", "deps": [{"pkg": "shared#0.1.0", "dep_kinds": [{"kind": null}]}]},
                    {"id": "shared#0.1.0", "deps": [{"pkg": "leaf#0.1.0", "dep_kinds": [{"kind": null}]}]},
                    {"id": "leaf#0.1.0", "deps": []},
                    {"id": "dev-cycle#0.1.0", "deps": [{"pkg": "app#0.1.0", "dep_kinds": [{"kind": null}]}]}
                ]
            }
        }"#;
        let name: CrateName = "app".parse().unwrap();
        let ver = CrateVersion::new("0.1.0".parse().unwrap());
        let meta = extract_cargo_metadata(json, &name, &ver).unwrap();

        assert!(meta.deps.contains("- `a` `^0.1` -> `0.1.0`"));
        assert!(meta.deps.contains("- `dev-cycle` `^0.1` -> `0.1.0` [dev]"));

        let tree = meta.tree.expect("resolve section should produce a tree");
        let expected = "\
app 0.1.0
  a 0.1.0
    shared 0.1.0
      leaf 0.1.0
  b 0.1.0
    shared 0.1.0 (*)
  dev-cycle 0.1.0 [dev]
    app 0.1.0 (*)";
        assert_eq!(tree, expected);
    }

    #[tokio::test]
    async fn registry_slot_with_unresolvable_offline_deps_falls_back_to_sparse_index() {
        use crate::cache::DEFAULT_LRU_CAPACITY;
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = r#"{"name":"demo","vers":"1.0.0","deps":[{"name":"serde","req":"^1.0","features":[],"optional":false,"default_features":true,"target":null,"kind":"normal"}],"features":{"default":["std"],"std":[]}}"#;
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = stream.read(&mut req);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let cache_dir = tempfile::TempDir::new().unwrap();
        let fake_reg = tempfile::TempDir::new().unwrap();
        fs::create_dir_all(fake_reg.path().join("src")).unwrap();
        fs::write(
            fake_reg.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nedition = \"2024\"\n[dev-dependencies]\nunresolvable-offline-dep-xyz = \"99.9.9\"\n",
        )
        .unwrap();
        fs::write(fake_reg.path().join("src/lib.rs"), "").unwrap();

        let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
        let name: CrateName = "demo".parse().unwrap();
        let ver = CrateVersion::new("1.0.0".parse().unwrap());
        let slot = CacheSlot::registry(name.clone(), ver.clone());
        let slot_dir = cache.slot_dir(&slot);
        fs::create_dir_all(&slot_dir).unwrap();

        // Case 1: Registry slot cached via `cache_crate` with `source.json` pointing to a Cargo registry dir.
        let src_meta = serde_json::json!({
            "crate_name": "demo",
            "version": "1.0.0",
            "origin": { "kind": "docs_rs" },
            "source_path": fake_reg.path()
        });
        fs::write(slot_dir.join("source.json"), src_meta.to_string()).unwrap();

        let base = format!("http://{addr}");
        let meta = load_metadata_with_index_base(&cache, &slot, &name, &ver, true, &base)
            .await
            .expect("registry slot with source.json must fall back to sparse index");
        assert!(
            meta.features.contains("- `default`: std"),
            "got: {}",
            meta.features
        );
        assert!(meta.deps.contains("- `serde` `^1.0`"), "got: {}", meta.deps);
        assert!(
            !fake_reg.path().join("Cargo.lock").exists(),
            "must never write Cargo.lock into external registry source dir"
        );

        // Case 2: Registry slot with extracted `source/Cargo.toml` whose deps cannot resolve offline.
        let _ = fs::remove_file(slot_dir.join("metadata.json"));
        let _ = fs::remove_file(slot_dir.join("source.json"));
        fs::create_dir_all(slot_dir.join("source/src")).unwrap();
        fs::write(
            slot_dir.join("source/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nedition = \"2024\"\n[dev-dependencies]\nunresolvable-offline-dep-xyz = \"99.9.9\"\n",
        )
        .unwrap();
        fs::write(slot_dir.join("source/src/lib.rs"), "").unwrap();

        let meta2 = load_metadata_with_index_base(&cache, &slot, &name, &ver, true, &base)
            .await
            .expect("unresolvable extracted registry source must fall back to sparse index");
        assert!(meta2.features.contains("- `default`: std"));
        assert!(meta2.deps.contains("- `serde` `^1.0`"));
        assert!(
            !slot_dir.join("source/Cargo.lock").exists(),
            "must never write Cargo.lock into cached source tree"
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn registry_slot_caches_sparse_index_fallback_after_failed_local_metadata() {
        use crate::cache::DEFAULT_LRU_CAPACITY;
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = r#"{"name":"demo","vers":"1.0.0","deps":[{"name":"serde","req":"^1.0","features":[],"optional":false,"default_features":true,"target":null,"kind":"normal"}],"features":{"default":["std"],"std":[]}}"#;
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let cache_dir = tempfile::TempDir::new().unwrap();
        let cache = DocsCache::new(cache_dir.path().to_path_buf(), DEFAULT_LRU_CAPACITY);
        let name: CrateName = "demo".parse().unwrap();
        let ver = CrateVersion::new("1.0.0".parse().unwrap());
        let slot = CacheSlot::registry(name.clone(), ver.clone());
        let slot_dir = cache.slot_dir(&slot);
        fs::create_dir_all(slot_dir.join("source/src")).unwrap();
        fs::write(
            slot_dir.join("source/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nedition = \"2024\"\n[dev-dependencies]\nunresolvable-offline-dep-xyz = \"99.9.9\"\n",
        )
        .unwrap();
        fs::write(slot_dir.join("source/src/lib.rs"), "").unwrap();

        let base = format!("http://{addr}");
        let first = load_metadata_with_index_base(&cache, &slot, &name, &ver, true, &base)
            .await
            .expect("first call falls back to sparse index");
        assert!(first.features.contains("- `default`: std"));
        server.join().unwrap();

        // Second call must hit cached metadata.json without re-running cargo metadata or fetching.
        let second = load_metadata_with_index_base(&cache, &slot, &name, &ver, true, &base)
            .await
            .expect("second call must reuse cached fallback metadata without network");
        assert_eq!(second.features, first.features);
        assert_eq!(second.deps, first.deps);
    }
}
