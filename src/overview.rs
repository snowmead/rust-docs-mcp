//! Compact crate overview: rustdoc module tree, features, direct dependencies,
//! and local `cargo metadata` dependency trees.

use crate::cache::{self, CacheSlot, DocsCache};
use crate::cache_tools::SourceParam;
use crate::docs_rs::DocsRsClient;
use crate::domain::{CrateName, CrateVersion, ItemPath};
use crate::mcp;
use crate::query;
use crate::rustdoc::{Crate, Item, ItemId, ItemKind};
use crate::sources::{self, CrateMetadata as SourceCrateMeta, SourceLoadError, SourceOrigin};
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{Display, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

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
    /// Exact version (`"4.6.10"`), semver requirement (`"^4"`), or `"latest"` (default: `"latest"`). `"latest"` and requirements read the newest matching version in the cache and ask crates.io only when none is cached; call `cache_crate` with `force: true` to move to the newest release.
    pub version: Option<String>,
    /// Sections to include (`"structure"`, `"features"`, `"deps"`, `"tree"`). Defaults to `["structure", "features", "deps"]`.
    pub sections: Option<Vec<OverviewSection>>,
    /// Maximum nesting depth for `structure` (`0` = root only). Unlimited when omitted.
    pub max_depth: Option<usize>,
    /// Optional module or item path to focus `structure` on (for example `"sync"` or `"tokio::sync"`).
    pub focus: Option<String>,
    /// Optional explicit source (`registry`, `git`, or `path`) to inspect cached Git or Path entries.
    #[serde(default)]
    pub source: Option<SourceParam>,
    /// Optional workspace member name when inspecting a multi-crate Git or Path workspace.
    #[serde(default)]
    pub member: Option<String>,
    /// Explicit Cargo features selecting the cached `cache_crate` feature build that `structure` reads. `tree` always resolves Cargo's default features.
    #[serde(default)]
    pub features: Option<Vec<String>>,
    /// Disable default features (`--no-default-features`) to select a cached feature build for `structure`.
    #[serde(default)]
    pub no_default_features: Option<bool>,
    /// Enable all features (`--all-features`) to select a cached feature build for `structure`.
    #[serde(default)]
    pub all_features: Option<bool>,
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

/// Builds both compact Markdown and structured [`CrateOverviewOutput`] for `params`.
///
/// # Errors
///
/// Returns an error message if input validation, version resolution, rustdoc
/// loading, focus lookup, or metadata retrieval fails.
pub async fn crate_overview(
    cache: &DocsCache,
    source: &DocsRsClient,
    params: CrateOverviewParams,
) -> Result<(String, CrateOverviewOutput), String> {
    let focus: Option<ItemPath> = params
        .focus
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(err)?;
    let defaults = [
        OverviewSection::Structure,
        OverviewSection::Features,
        OverviewSection::Deps,
    ];
    let sections = params.sections.as_deref().unwrap_or(&defaults);
    let flags = mcp::FeatureFlags {
        features: params.features,
        no_default_features: params.no_default_features,
        all_features: params.all_features,
    };
    // Feature options select only the docs that `structure` reads, but are still validated.
    let flags = if sections.contains(&OverviewSection::Structure) {
        flags
    } else {
        sources::FeatureOptions::new(
            flags.features,
            flags.no_default_features,
            flags.all_features,
        )
        .map_err(err)?;
        mcp::FeatureFlags::default()
    };
    let target = mcp::resolve_target(
        cache,
        source,
        &params.crate_name,
        params.version.as_deref(),
        params.source,
        params.member.as_deref(),
        flags,
    )
    .await
    .map_err(err)?;

    let mut out = format!("# {} {}\n", target.name, target.version);
    let mut structure_out = None;
    let mut features_out = None;
    let mut deps_out = None;
    let mut tree_out = None;

    if sections.contains(&OverviewSection::Structure) {
        let krate = mcp::load_target(cache, source, &target)
            .await
            .map_err(err)?;
        let tree = render_structure(
            &krate,
            &target.name,
            &target.version,
            focus.as_ref(),
            params.max_depth,
        )?;
        let _ = writeln!(out, "\n## Structure\n\n```text\n{tree}\n```");
        structure_out = Some(tree);
    }

    if sections
        .iter()
        .any(|s| !matches!(s, OverviewSection::Structure))
    {
        let want_tree = sections.contains(&OverviewSection::Tree);
        let tree_fetch_err = if want_tree {
            fetch_source_for_tree(cache, source, &target.slot).await?
        } else {
            None
        };
        let meta = load_metadata(cache, source, &target, want_tree).await?;
        if sections.contains(&OverviewSection::Features) {
            let _ = writeln!(out, "\n## Features\n\n{}", meta.features);
            features_out = Some(meta.features);
        }
        if sections.contains(&OverviewSection::Deps) {
            let _ = writeln!(out, "\n## Dependencies\n\n{}", meta.deps);
            deps_out = Some(meta.deps);
        }
        if sections.contains(&OverviewSection::Tree) {
            let body = match (meta.tree.as_deref(), tree_fetch_err, meta.local_metadata) {
                (Some(t), _, _) => format!("```text\n{t}\n```"),
                (None, Some(e), _) => format!(
                    "*Unavailable: failed to fetch the source archive ({e}); use `deps` for direct dependencies.*"
                ),
                (None, None, LocalMetadataState::Unavailable) => "*Unavailable: offline `cargo metadata` could not resolve the dependencies; use `deps` for direct dependencies.*".to_owned(),
                (None, None, LocalMetadataState::NotTried) => "*Unavailable for docs.rs-only crates without local source; use `deps` for direct dependencies.*".to_owned(),
            };
            let _ = writeln!(out, "\n## Dependency Tree\n\n{body}");
            tree_out = meta.tree;
        }
    }
    let data = CrateOverviewOutput {
        crate_name: target.name.as_str().to_owned(),
        version: target.version.to_string(),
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

struct StructureCtx<'a> {
    krate: &'a Crate,
    max_depth: Option<usize>,
    visited: HashSet<ItemId>,
    out: String,
}

/// Whether local `cargo metadata` is ruled out for a registry crate's `metadata.json`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LocalMetadataState {
    /// No local run has failed yet; also the default for files written before this field.
    #[default]
    NotTried,
    /// Local `cargo metadata` failed, so the sparse-index metadata is final.
    Unavailable,
}

/// Role of the cache slot whose `metadata.json` is being loaded.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MetadataSlot {
    /// Crates.io registry slot (`crates/<name>/<version>/`).
    Registry,
    /// Slot root for a local Path or Git single-package / targeted-member build.
    LocalRoot,
    /// Workspace member subdirectory (`members/<member>/`) under a Path or Git slot.
    LocalMember,
}

/// `metadata.json` read or built from a local manifest, or why it is missing.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    package_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    workspace_members: Vec<String>,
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
    manifest_path: PathBuf,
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
        let vis = query::format_visibility(&item.visibility);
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

/// Returns the `crate_overview` metadata file for a slot or one of its workspace members.
pub(crate) fn metadata_path(cache: &DocsCache, slot: &CacheSlot, member: Option<&str>) -> PathBuf {
    cache
        .slot_variant_json_path(slot, member, None)
        .with_file_name("metadata.json")
}

async fn load_metadata(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    target: &mcp::CrateTarget,
    want_tree: bool,
) -> Result<CrateMetadata, String> {
    // Metadata stored for a member describes that member's package, whatever `crate` says.
    let member: Option<CrateName> = target
        .member
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(err)?;
    let name = member.as_ref().unwrap_or(&target.name);
    let version = &target.version;
    let slot_kind = match (&target.slot, target.member.as_deref()) {
        (
            CacheSlot::Registry {
                name: _,
                version: _,
            },
            _,
        ) => MetadataSlot::Registry,
        (
            CacheSlot::Git {
                url_hash: _,
                commit: _,
            }
            | CacheSlot::Path { path_hash: _ },
            Some(_),
        ) => MetadataSlot::LocalMember,
        (
            CacheSlot::Git {
                url_hash: _,
                commit: _,
            }
            | CacheSlot::Path { path_hash: _ },
            None,
        ) => MetadataSlot::LocalRoot,
    };
    let slot_dir = cache.slot_dir(&target.slot);
    let meta_path = metadata_path(cache, &target.slot, target.member.as_deref());
    let local_state =
        match load_disk_metadata(&slot_dir, &meta_path, name, version, slot_kind, want_tree).await?
        {
            DiskMetadata::Ready(meta) => return Ok(meta),
            DiskMetadata::Missing { local_state } => local_state,
        };
    if slot_kind != MetadataSlot::Registry {
        return Err(format!(
            "local source metadata unavailable for `{name}` {version}"
        ));
    }
    let body = docs_rs.fetch_sparse_index(name).await.map_err(err)?.body;
    let mut meta = parse_sparse_index_metadata(&body, name, version)?;
    meta.local_metadata = local_state;
    write_disk_metadata(&meta_path, &meta).await?;
    Ok(meta)
}

/// Fetches a registry crate's source archive while its dependency tree is still pending.
///
/// Returns the fetch error for the Tree section. Nothing records the failure, so the next
/// tree request retries the fetch.
async fn fetch_source_for_tree(
    cache: &DocsCache,
    docs_rs: &DocsRsClient,
    slot: &CacheSlot,
) -> Result<Option<SourceLoadError>, String> {
    let CacheSlot::Registry { name, version } = slot else {
        return Ok(None);
    };
    let dir = cache.slot_dir(slot);
    let meta_path = metadata_path(cache, slot, None);
    let pending = tokio::task::spawn_blocking(move || {
        if !local_tree_pending(sources::read_json::<CrateMetadata>(&meta_path).as_ref()) {
            return false;
        }
        let source_meta = sources::read_json::<SourceCrateMeta>(&dir.join("source.json"));
        local_manifest_in(&dir, source_meta.as_ref(), None).is_none()
    })
    .await
    .map_err(err)?;
    if !pending {
        return Ok(None);
    }
    Ok(
        sources::fetch_registry_source_if_missing(cache, docs_rs, name, version)
            .await
            .err(),
    )
}

/// Returns `true` until a local `cargo metadata` run has built or ruled out the tree.
fn local_tree_pending(cached: Option<&CrateMetadata>) -> bool {
    cached.is_none_or(|c| c.tree.is_none() && c.local_metadata == LocalMetadataState::NotTried)
}

async fn write_disk_metadata(path: &Path, meta: &CrateMetadata) -> Result<(), String> {
    let bytes = serde_json::to_vec(meta).map_err(err)?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || cache::write_atomic(&path, &bytes))
        .await
        .map_err(err)?
        .map_err(err)
}

fn local_manifest_in(
    dir: &Path,
    source_meta: Option<&SourceCrateMeta>,
    registry_fallback: Option<(&CrateName, &CrateVersion)>,
) -> Option<PathBuf> {
    source_meta
        .and_then(|m| m.source_path.as_ref())
        .map(|p| {
            if p.is_file() {
                p.clone()
            } else {
                p.join("Cargo.toml")
            }
        })
        .filter(|p| p.is_file())
        .or_else(|| {
            let fallback = dir.join("source").join("Cargo.toml");
            fallback.is_file().then_some(fallback)
        })
        .or_else(|| {
            let (name, version) = registry_fallback?;
            let path = sources::find_cargo_registry_source(name, version)?.join("Cargo.toml");
            path.is_file().then_some(path)
        })
}

/// Reads `meta_path`, or builds it with `cargo metadata` from a manifest in `slot_dir`.
async fn load_disk_metadata(
    slot_dir: &Path,
    meta_path: &Path,
    name: &CrateName,
    version: &CrateVersion,
    slot_kind: MetadataSlot,
    want_tree: bool,
) -> Result<DiskMetadata, String> {
    let (dir, path) = (slot_dir.to_path_buf(), meta_path.to_path_buf());
    let registry = (slot_kind == MetadataSlot::Registry).then(|| (name.clone(), version.clone()));
    let (cached, source_meta, manifest) = tokio::task::spawn_blocking(
        move || -> (Option<CrateMetadata>, Option<SourceCrateMeta>, Option<PathBuf>) {
            let cached = sources::read_json::<CrateMetadata>(&path);
            let source_meta = sources::read_json::<SourceCrateMeta>(&dir.join("source.json"));
            // Probe `$CARGO_HOME` only for a requested tree that no local run has settled.
            let probe = if want_tree && local_tree_pending(cached.as_ref()) {
                registry.as_ref().map(|(n, v)| (n, v))
            } else {
                None
            };
            let manifest = local_manifest_in(&dir, source_meta.as_ref(), probe);
            (cached, source_meta, manifest)
        },
    )
    .await
    .map_err(err)?;

    let (recorded_name, local_origin_dir, needs_sibling_verify) = match slot_kind {
        MetadataSlot::LocalRoot => {
            let recorded = source_meta
                .as_ref()
                .and_then(SourceCrateMeta::recorded_package_name);
            let origin_dir = source_meta.as_ref().and_then(|m| match &m.origin {
                SourceOrigin::LocalPath { path } => Some(path.as_path()),
                SourceOrigin::DocsRs
                | SourceOrigin::CargoRegistry { path: _ }
                | SourceOrigin::CrateArchive
                | SourceOrigin::Git {
                    url: _,
                    reference: _,
                    commit: _,
                    full_commit: _,
                } => None,
            });
            if let Some(meta) = cached.as_ref()
                && let Some(pkg) = meta.package_name.as_deref()
                && let Some(msg) =
                    sources::sibling_mismatch_error(pkg, name, &meta.workspace_members)
            {
                return Err(msg);
            }
            // Legacy 1.0.0 `metadata.json` files lack `package_name`; refresh once when a
            // different caller name reads a slot whose `source.json` also lacks `workspace_members`.
            let source_has_members = source_meta
                .as_ref()
                .is_some_and(|m| !m.workspace_members.is_empty());
            let verify = !source_has_members
                && cached.as_ref().is_some_and(|c| c.package_name.is_none())
                && recorded
                    .and_then(|r| r.parse::<CrateName>().ok())
                    .is_none_or(|rec| !rec.same_package(name));
            (recorded, origin_dir, verify)
        }
        MetadataSlot::Registry | MetadataSlot::LocalMember => (None, None, false),
    };

    let manifest = match manifest {
        Some(manifest) if local_tree_pending(cached.as_ref()) || needs_sibling_verify => manifest,
        Some(_) | None => {
            return Ok(cached.map_or(
                DiskMetadata::Missing {
                    local_state: LocalMetadataState::NotTried,
                },
                DiskMetadata::Ready,
            ));
        }
    };
    match run_cargo_metadata(manifest, recorded_name, local_origin_dir, name, version).await {
        Ok(meta) => {
            write_disk_metadata(meta_path, &meta).await?;
            Ok(DiskMetadata::Ready(meta))
        }
        Err(e) if slot_kind != MetadataSlot::Registry => Err(e),
        // Registry dependencies may not resolve offline. Record that, so later calls reuse the
        // sparse-index metadata instead of rerunning `cargo metadata`.
        Err(_) => match cached {
            Some(mut cached) => {
                cached.local_metadata = LocalMetadataState::Unavailable;
                write_disk_metadata(meta_path, &cached).await?;
                Ok(DiskMetadata::Ready(cached))
            }
            None => Ok(DiskMetadata::Missing {
                local_state: LocalMetadataState::Unavailable,
            }),
        },
    }
}

fn canonicalize_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Runs offline `cargo metadata` for `manifest` and extracts the crate's metadata.
async fn run_cargo_metadata(
    manifest: PathBuf,
    recorded_name: Option<&str>,
    local_origin_dir: Option<&Path>,
    name: &CrateName,
    version: &CrateVersion,
) -> Result<CrateMetadata, String> {
    // Never write a `Cargo.lock` into the source tree: use `--locked` when a lockfile already
    // exists, or run `cargo metadata` against a temporary copy of the source tree otherwise.
    let manifest_dir = manifest
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let has_lockfile = manifest_dir.join("Cargo.lock").is_file();
    let origin_rel = local_origin_dir.and_then(|origin| {
        let canon_manifest = canonicalize_or_self(&manifest_dir);
        let canon_origin = canonicalize_or_self(origin);
        let rel = canon_origin
            .strip_prefix(&canon_manifest)
            .ok()?
            .to_path_buf();
        Some((canon_origin, rel))
    });
    let (_tmp_copy, run_manifest) = if has_lockfile {
        (None, manifest)
    } else {
        let copy_src = manifest_dir.clone();
        let tmp = tokio::task::spawn_blocking(move || -> Result<tempfile::TempDir, String> {
            let tmp = tempfile::tempdir().map_err(err)?;
            sources::copy_tree(&copy_src, tmp.path(), &["target", ".git"]).map_err(err)?;
            Ok(tmp)
        })
        .await
        .map_err(err)??;
        let path = tmp.path().join("Cargo.toml");
        (Some(tmp), path)
    };
    let expected_pkg_dir = origin_rel.map(|(canon_origin, rel)| {
        if has_lockfile {
            canon_origin
        } else {
            let run_root = canonicalize_or_self(run_manifest.parent().unwrap_or(Path::new(".")));
            if rel.as_os_str().is_empty() {
                run_root
            } else {
                run_root.join(rel)
            }
        }
    });

    let mut cmd = Command::new("cargo");
    cmd.args(["metadata", "--format-version", "1", "--offline"]);
    if has_lockfile {
        cmd.arg("--locked");
    }
    cmd.arg("--manifest-path")
        .arg(&run_manifest)
        .env("CARGO_TERM_COLOR", "never");
    sources::sanitize_cargo_env(&mut cmd);
    let out = sources::run_cmd(cmd, Duration::from_secs(60), "cargo metadata")
        .await
        .map_err(err)?;
    if !out.status.success() {
        return Err(format!(
            "`cargo metadata` failed (exit {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    extract_cargo_metadata(
        &out.stdout,
        recorded_name,
        expected_pkg_dir.as_deref(),
        name,
        version,
    )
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
        package_name: None,
        workspace_members: Vec::new(),
    })
}

fn extract_cargo_metadata(
    json_bytes: &[u8],
    recorded_name: Option<&str>,
    expected_pkg_dir: Option<&Path>,
    crate_name: &CrateName,
    version: &CrateVersion,
) -> Result<CrateMetadata, String> {
    let meta: CargoMetadata = serde_json::from_slice(json_bytes).map_err(err)?;
    let ver = version.to_string();
    let ws: HashSet<&str> = meta.workspace_members.iter().map(String::as_str).collect();
    // Only workspace packages, so a dependency's name cannot fill the cache entry.
    let ws_packages: Vec<&CargoPackage> = meta
        .packages
        .iter()
        .filter(|p| ws.contains(p.id.as_str()))
        .collect();
    let mut ws_pkg_names: Vec<String> = ws_packages.iter().map(|p| p.name.clone()).collect();
    ws_pkg_names.sort();
    ws_pkg_names.dedup();
    let pick = |target: &str| {
        let exact = ws_packages
            .iter()
            .copied()
            .filter(|p| p.name == target)
            .max_by_key(|p| p.version == ver);
        if exact.is_some() {
            return exact;
        }
        let target_parsed: CrateName = target.parse().ok()?;
        ws_packages
            .iter()
            .copied()
            .filter(|p| {
                p.name
                    .parse::<CrateName>()
                    .is_ok_and(|parsed| parsed.same_package(&target_parsed))
            })
            .max_by_key(|p| p.version == ver)
    };
    // The name recorded in `source.json` wins when it names a workspace package; for a legacy
    // `LocalPath` slot with a non-workspace alias, fall back lazily to the manifest at
    // `origin.path`; otherwise the caller's name is used.
    let recorded_pkg = recorded_name.and_then(pick).or_else(|| {
        let dir = expected_pkg_dir?;
        ws_packages.iter().copied().find(|p| {
            p.manifest_path
                .parent()
                .is_some_and(|parent| canonicalize_or_self(parent) == dir)
        })
    });
    if let Some(rec) = recorded_pkg
        && let Some(msg) = sources::sibling_mismatch_error(&rec.name, crate_name, &ws_pkg_names)
    {
        return Err(msg);
    }
    let selected = recorded_pkg
        .or_else(|| pick(crate_name.as_str()))
        .ok_or_else(|| {
            format!("package `{crate_name}` is not a workspace member in `cargo metadata`")
        })?;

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
        package_name: Some(selected.name.clone()),
        workspace_members: ws_pkg_names,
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
    use std::fs;

    fn client_for(base: &str) -> DocsRsClient {
        DocsRsClient::with_endpoints(crate::docs_rs::Endpoints {
            index: base.to_owned(),
            docs: base.to_owned(),
            archive: base.to_owned(),
        })
        .unwrap()
    }

    fn registry_target(name: &CrateName, version: &CrateVersion) -> mcp::CrateTarget {
        mcp::CrateTarget {
            name: name.clone(),
            version: version.clone(),
            slot: CacheSlot::registry(name.clone(), version.clone()),
            member: None,
            features: sources::FeatureOptions::Auto,
            variant: None,
        }
    }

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
        let meta = extract_cargo_metadata(json, None, None, &name, &ver).unwrap();
        // Legacy-cased registry slot name still matches `app` via same_package fallback.
        let cased: CrateName = "App".parse().unwrap();
        assert_eq!(
            extract_cargo_metadata(json, None, None, &cased, &ver)
                .unwrap()
                .package_name
                .as_deref(),
            Some("app")
        );
        // A dependency is no workspace member, so its name cannot select it.
        let leaf: CrateName = "leaf".parse().unwrap();
        assert!(extract_cargo_metadata(json, None, None, &leaf, &ver).is_err());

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

        let client = client_for(&format!("http://{addr}"));
        let meta = load_metadata(&cache, &client, &registry_target(&name, &ver), false)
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

        let meta2 = load_metadata(&cache, &client, &registry_target(&name, &ver), false)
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

        let client = client_for(&format!("http://{addr}"));
        let first = load_metadata(&cache, &client, &registry_target(&name, &ver), false)
            .await
            .expect("first call falls back to sparse index");
        assert!(first.features.contains("- `default`: std"));
        server.join().unwrap();

        // Second call must hit cached metadata.json without re-running cargo metadata or fetching.
        let second = load_metadata(&cache, &client, &registry_target(&name, &ver), false)
            .await
            .expect("second call must reuse cached fallback metadata without network");
        assert_eq!(second.features, first.features);
        assert_eq!(second.deps, first.deps);
    }
}
