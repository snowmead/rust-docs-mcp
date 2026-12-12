//! Rust item resolution and compact Markdown rendering over [`Crate`].
//!
//! [`Crate`]: crate::rustdoc::Crate

use crate::domain::{CrateName, CrateVersion, DomainError, ItemPath};
use crate::rustdoc::{
    Abi, AssocItemConstraint, AssocItemConstraintKind, Crate, FnParam, Function, FunctionHeader,
    FunctionSignature, GenericArg, GenericArgs, GenericBound, GenericParam, GenericParamKind,
    Generics, Item, ItemId, ItemKind, LOCAL_CRATE_ID, Lenient, MacroKind, Module, Path,
    PreciseCapturingArg, StructKind, Term, TraitBoundModifier, Type, VariantKind, Visibility,
    WherePredicate,
};
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::ops::ControlFlow;
use std::str::FromStr;
use thiserror::Error;

/// Near-name suggestion bounds for missing-item errors (`len / 3`, clamped, top 3).
const MAX_SUGGESTIONS: usize = 3;
const MAX_SUGGESTION_DISTANCE: usize = 4;
const SUGGESTION_LEN_DIVISOR: usize = 3;
/// Upper bound on candidate names inspected per missing-item lookup.
const MAX_SUGGESTION_CANDIDATES: usize = 512;
/// Upper bound on near middle-segment candidates probed for a resolving tail.
const MAX_MIDDLE_PROBES: usize = 8;

/// Sections that [`render_item`] and `get_item` can include in Markdown output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(rename_all = "snake_case")]
pub enum IncludeSection {
    /// Fenced Rust declaration signature.
    Signature,
    /// Rendered rustdoc documentation comments.
    Docs,
    /// Inherent methods, trait associated items, and notable trait implementations.
    Methods,
    /// Source file snippet around the item's span with surrounding context lines.
    Source,
}

impl IncludeSection {
    /// Returns the default sections included when the caller omits `include`.
    pub fn default_set() -> [Self; 3] {
        [Self::Signature, Self::Docs, Self::Methods]
    }
}

/// Identifies an item inside a crate by either numeric rustdoc [`ItemId`] or [`ItemPath`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemSelector {
    /// Lookup by numeric rustdoc item ID.
    Id(ItemId),
    /// Lookup by Rust item path.
    Path(ItemPath),
}

impl FromStr for ItemSelector {
    type Err = DomainError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let trimmed = input.trim();
        let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let raw = digits
                .parse::<u32>()
                .map_err(|_| DomainError::InvalidItemPath {
                    input: input.to_owned(),
                    reason: "item ID must fit in u32",
                })?;
            return Ok(Self::Id(ItemId::new(raw)));
        }
        Ok(Self::Path(trimmed.parse()?))
    }
}

impl fmt::Display for ItemSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => write!(f, "#{id}"),
            Self::Path(path) => write!(f, "{path}"),
        }
    }
}

/// Errors produced when looking up an item in a parsed [`Crate`].
#[derive(Debug, Error)]
pub enum QueryError {
    /// No item in the crate matched the requested path or ID.
    #[error("item `{selector}` not found in crate `{crate_name}` {version}{reexports}")]
    ItemNotFound {
        /// Requested crate name.
        crate_name: CrateName,
        /// Resolved crate version.
        version: CrateVersion,
        /// Requested item path or ID.
        selector: ItemSelector,
        /// Where to look next.
        reexports: Reexports,
    },
    /// Caller provided neither `path` nor `items`, both at once, or an empty `items` list.
    #[error("{reason}")]
    InvalidTarget {
        /// Explanation of the invalid target selection.
        reason: &'static str,
    },
}

/// Paths in other crates and near same-module names for a failed lookup.
///
/// Rustdoc JSON does not inline another crate's items, so a failed path lookup names the
/// re-exports that may hold the item, near names in the same module, and `search_items`.
#[derive(Debug, Default)]
pub struct Reexports {
    details: Option<Box<MissDetails>>,
}

#[derive(Debug, Default)]
struct MissDetails {
    hops: Vec<ReexportHop>,
    suggestions: Vec<Suggestion>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Suggestion {
    dist: usize,
    exact: usize,
    path: String,
}

/// One external re-export hop discovered during path lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReexportHop {
    prefix: String,
    via: String,
    pub(crate) target: ItemPath,
}

/// Extracts an external [`ReexportHop`] from a `use` item whose target lives in another crate.
pub(crate) fn external_use_hop(
    krate: &Crate,
    item: &Item,
    via: &str,
    rem: &[String],
) -> Option<ReexportHop> {
    let ItemKind::Use(import) = &item.inner else {
        return None;
    };
    let summary = import.id.and_then(|id| krate.paths.get(&id))?;
    if summary.crate_id == LOCAL_CRATE_ID || summary.path.is_empty() {
        return None;
    }
    let mut full = summary.path.clone();
    full.extend_from_slice(rem);
    let (prefix, via) = (summary.path.join("::"), via.to_owned());
    let target = full.join("::").parse().ok()?;
    Some(ReexportHop {
        prefix,
        via,
        target,
    })
}

impl Reexports {
    pub(crate) fn hops(&self) -> &[ReexportHop] {
        self.details.as_deref().map_or(&[], |d| &d.hops)
    }

    /// Rewrites suggestions from a failed re-export hop into the facade path namespace.
    pub(crate) fn merge_from_hop(&mut self, hop: &ReexportHop, src: &Self) {
        let Some(src) = src.details.as_deref().filter(|d| !d.suggestions.is_empty()) else {
            return;
        };
        let dst = &mut self.details.get_or_insert_with(Box::default).suggestions;
        for s in &src.suggestions {
            if let Some(rest) = s.path.strip_prefix(&hop.prefix)
                && (rest.is_empty() || rest.starts_with("::"))
            {
                let (dist, exact, path) = (s.dist, s.exact, format!("{}{rest}", hop.via));
                dst.push(Suggestion { dist, exact, path });
            }
        }
        dst.sort();
        let mut seen = HashSet::new();
        dst.retain(|s| seen.insert(s.path.clone()));
        dst.truncate(MAX_SUGGESTIONS);
    }

    fn for_miss(krate: &Crate, segments: &[String], parents: &[ResolvedItem<'_>]) -> Self {
        let hops = nearest_reexports(krate, segments);
        let suggestions = suggest_names(krate, segments, parents);
        let details = (!hops.is_empty() || !suggestions.is_empty())
            .then(|| Box::new(MissDetails { hops, suggestions }));
        Self { details }
    }
}

/// Collects the re-exports of other crates at the point where `segments` stops resolving.
fn nearest_reexports(krate: &Crate, segments: &[String]) -> Vec<ReexportHop> {
    let Some(mut current) = krate.index.get(&krate.root) else {
        return Vec::new();
    };
    for (idx, seg) in segments.iter().enumerate().skip(1) {
        let ItemKind::Module(module) = &current.inner else {
            break;
        };
        let children = step_children(krate, &[current], seg);
        if let Some(submod) = children
            .iter()
            .find(|i| matches!(i.inner, ItemKind::Module(_)))
        {
            current = submod;
            continue;
        }
        use ItemKind as K;
        let leaf = |k: &ItemKind| {
            matches!(
                k,
                K::Use(_) | K::Function(_) | K::Constant(_) | K::Static(_)
            ) || matches!(k, K::Macro(_) | K::ProcMacro(_))
        };
        if children.iter().any(|item| !leaf(&item.inner)) {
            return Vec::new();
        }
        let uses: Vec<_> = children
            .into_iter()
            .filter(|item| matches!(item.inner, ItemKind::Use(_)))
            .collect();
        if !uses.is_empty() {
            let via = segments[..=idx].join("::");
            let mut hops = Vec::new();
            for item in uses {
                if let Some(hop) = external_use_hop(krate, item, &via, &segments[idx + 1..])
                    && !hops.contains(&hop)
                {
                    hops.push(hop);
                }
            }
            return hops;
        }
        let glob_via = segments[..idx].join("::");
        return module
            .items
            .iter()
            .filter_map(|id| krate.index.get(id))
            .filter(|item| matches!(&item.inner, ItemKind::Use(imp) if imp.is_glob))
            .filter_map(|item| external_use_hop(krate, item, &glob_via, &segments[idx..]))
            .collect();
    }
    Vec::new()
}

impl fmt::Display for Reexports {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (mut use_lead, mut this_lead) = ("; use", "; this");
        if let Some(d) = self.details.as_deref()
            && !d.suggestions.is_empty()
        {
            let fmt = |s: &Suggestion| format!("`{}`", s.path);
            let list: Vec<_> = d.suggestions.iter().map(fmt).collect();
            write!(f, ". Did you mean {}?", list.join(", "))?;
            (use_lead, this_lead) = (" Use", " This");
        }
        let mut sources: Vec<&str> = Vec::new();
        for hop in self.hops() {
            if !sources.contains(&hop.prefix.as_str()) {
                sources.push(&hop.prefix);
            }
        }
        if sources.is_empty() {
            return write!(f, "{use_lead} `search_items` to find its path");
        }
        let globs: Vec<_> = sources.iter().map(|s| format!("`{s}::*`")).collect();
        let globs = globs.join(", ");
        let std_only = sources
            .iter()
            .all(|s| matches!(s.split("::").next(), Some("std" | "core" | "alloc")));
        if std_only {
            return write!(
                f,
                "{this_lead} path re-exports {globs} from the standard library, \
                 which this server does not serve"
            );
        }
        write!(
            f,
            "{this_lead} path re-exports {globs} from another crate, where the item may be \
             documented; otherwise use `search_items` to find its path"
        )
    }
}

/// Resolved item reference alongside its canonical display path.
pub struct ResolvedItem<'a> {
    /// The resolved rustdoc item.
    pub item: &'a Item,
    /// Canonical `::`-joined path of the item.
    pub path: String,
}

/// Resolves either a Rust [`ItemPath`] or a numeric [`ItemId`] inside `krate`,
/// returning all matching items (for example, a module and a same-named macro or
/// function, or both a method and a same-named field).
///
/// When `id_paths` is supplied (typically from [`crate::search::SearchIndex::id_paths`]),
/// numeric ID lookups reuse its O(1) public path mapping instead of falling back to
/// private `krate.paths` or scanning owners.
///
/// # Errors
///
/// Returns [`QueryError::ItemNotFound`] if no item matches.
pub fn resolve_selector_all<'a>(
    krate: &'a Crate,
    crate_name: &CrateName,
    version: &CrateVersion,
    selector: &ItemSelector,
    id_paths: Option<&HashMap<ItemId, String>>,
) -> Result<Vec<ResolvedItem<'a>>, QueryError> {
    match selector {
        ItemSelector::Id(id) => {
            let item = krate
                .index
                .get(id)
                .ok_or_else(|| QueryError::ItemNotFound {
                    crate_name: crate_name.clone(),
                    version: version.clone(),
                    selector: ItemSelector::Id(*id),
                    reexports: Reexports::default(),
                })?;
            let path = id_paths
                .and_then(|paths| paths.get(id).cloned())
                .unwrap_or_else(|| canonical_path_for_id(krate, item, id_paths));
            Ok(vec![ResolvedItem { item, path }])
        }
        ItemSelector::Path(path) => resolve_item_all(krate, crate_name, version, path),
    }
}

/// Resolves `item_path` inside `krate`, returning every item sharing that path
/// (for example a module, function, macro, or re-export in different namespaces,
/// or a type's same-named method and field).
///
/// # Errors
///
/// Returns [`QueryError::ItemNotFound`] if no item matches the path.
pub fn resolve_item_all<'a>(
    krate: &'a Crate,
    crate_name: &CrateName,
    version: &CrateVersion,
    item_path: &ItemPath,
) -> Result<Vec<ResolvedItem<'a>>, QueryError> {
    let candidate = normalize_path(krate, crate_name, item_path);
    let exact = lookup_exact_all(krate, &candidate);
    if !exact.is_empty() {
        return Ok(exact);
    }

    let mut parents = Vec::new();
    if let Some((assoc_name, parent_segments)) = candidate.split_last()
        && !parent_segments.is_empty()
    {
        parents = lookup_exact_all(krate, parent_segments);
        let mut members = Vec::new();
        let mut seen = HashSet::new();
        for parent in &parents {
            let _ = visit_associated_items(krate, parent.item, |name, item| {
                if name == assoc_name && seen.insert(item.id) {
                    let path = format!("{}::{assoc_name}", parent.path);
                    members.push(ResolvedItem { item, path });
                }
                ControlFlow::Continue(())
            });
        }
        if !members.is_empty() {
            return Ok(members);
        }
    }

    Err(QueryError::ItemNotFound {
        crate_name: crate_name.clone(),
        version: version.clone(),
        selector: ItemSelector::Path(item_path.clone()),
        reexports: Reexports::for_miss(krate, &candidate, &parents),
    })
}

/// Resolves `item_path` inside `krate`, supporting canonical paths, re-exports,
/// crate-root-omitted paths, and associated items (`Type::method`, `Enum::Variant`).
///
/// When multiple items share a path, prefers a module so tree-focused callers
/// such as `crate_overview` descend into the module.
///
/// # Errors
///
/// Returns [`QueryError::ItemNotFound`] if no item matches the path.
pub fn resolve_item<'a>(
    krate: &'a Crate,
    crate_name: &CrateName,
    version: &CrateVersion,
    item_path: &ItemPath,
) -> Result<ResolvedItem<'a>, QueryError> {
    let mut items = resolve_item_all(krate, crate_name, version, item_path)?;
    if let Some(idx) = items
        .iter()
        .position(|resolved| matches!(resolved.item.inner, ItemKind::Module(_)))
    {
        return Ok(items.swap_remove(idx));
    }
    items
        .into_iter()
        .next()
        .ok_or_else(|| QueryError::ItemNotFound {
            crate_name: crate_name.clone(),
            version: version.clone(),
            selector: ItemSelector::Path(item_path.clone()),
            reexports: Reexports::default(),
        })
}

/// Renders a resolved item into compact Markdown according to `include`.
pub fn render_item(
    krate: &Crate,
    crate_name: &CrateName,
    version: &CrateVersion,
    resolved: &ResolvedItem<'_>,
    include: &[IncludeSection],
) -> String {
    render_item_as(krate, crate_name, version, resolved, include, None)
}

/// Renders a resolved item, optionally noting the re-export path it was reached through.
pub(crate) fn render_item_as(
    krate: &Crate,
    crate_name: &CrateName,
    version: &CrateVersion,
    resolved: &ResolvedItem<'_>,
    include: &[IncludeSection],
    reexported_as: Option<&str>,
) -> String {
    let mut out = String::new();
    let kind = resolved.item.kind_tag();
    let title = reexported_as.unwrap_or(&resolved.path);
    let rel = reexported_as.map_or("in", |_| "re-exported from");
    let _ = writeln!(out, "# {title}\n\n*{kind} {rel} {crate_name} {version}*");

    if include.contains(&IncludeSection::Signature) {
        let sig = render_signature(krate, resolved.item);
        let _ = writeln!(out, "\n```rust\n{sig}\n```");
    }

    if include.contains(&IncludeSection::Docs)
        && let Some(docs) = resolved
            .item
            .docs
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let _ = writeln!(out, "\n## Docs\n\n{docs}");
    }

    if include.contains(&IncludeSection::Methods) {
        render_methods_section(krate, resolved.item, &mut out);
    }

    out.trim_end().to_owned()
}

pub(crate) fn normalize_path(
    krate: &Crate,
    crate_name: &CrateName,
    item_path: &ItemPath,
) -> Vec<String> {
    let root_ident = krate
        .index
        .get(&krate.root)
        .and_then(|i| i.name.as_deref())
        .map_or_else(|| crate_name.lib_ident(), str::to_owned);
    let raw = item_path.segments();
    let lib_ident = crate_name.lib_ident();
    let mut normalized = Vec::with_capacity(raw.len() + 1);
    normalized.push(root_ident.clone());
    match raw.split_first() {
        Some((first, rest))
            if *first == root_ident || first == crate_name.as_str() || *first == lib_ident =>
        {
            normalized.extend_from_slice(rest);
        }
        Some(_) | None => normalized.extend_from_slice(raw),
    }
    normalized
}

fn lookup_exact_all<'a>(krate: &'a Crate, segments: &[String]) -> Vec<ResolvedItem<'a>> {
    // Walk the module tree alongside `krate.paths` so external `pub use` re-exports
    // and glob re-exports (absent from `krate.paths` at `segments`) are included too.
    let mut local = walk_module_path_all(krate, segments);
    let mut non_local = Vec::new();

    for (id, summary) in &krate.paths {
        if summary.path.as_slice() == segments
            && let Some(item) = krate.index.get(id)
        {
            if summary.crate_id == LOCAL_CRATE_ID {
                local.push(item);
            } else if local.is_empty() {
                non_local.push(item);
            }
        }
    }

    let mut found = if !local.is_empty() { local } else { non_local };
    found.sort_by_key(|item| item.id);
    found.dedup_by_key(|item| item.id);
    let path = segments.join("::");
    found
        .into_iter()
        .map(|item| ResolvedItem {
            item,
            path: path.clone(),
        })
        .collect()
}

fn walk_module_path_all<'a>(krate: &'a Crate, segments: &[String]) -> Vec<&'a Item> {
    let Some((first, rest)) = segments.split_first() else {
        return Vec::new();
    };
    match krate.index.get(&krate.root) {
        Some(root) if root.name.as_deref() == Some(first.as_str()) => walk_from(krate, root, rest),
        Some(_) | None => Vec::new(),
    }
}

fn walk_from<'a>(krate: &'a Crate, start: &'a Item, segs: &[String]) -> Vec<&'a Item> {
    let mut current = vec![start];
    for seg in segs {
        current = step_children(krate, &current, seg);
        if current.is_empty() {
            break;
        }
    }
    current
}

fn step_children<'a>(krate: &'a Crate, holders: &[&'a Item], seg: &str) -> Vec<&'a Item> {
    let mut next = Vec::new();
    let mut seen = HashSet::new();
    for item in holders {
        if let ItemKind::Module(module) = &item.inner {
            let _ = visit_module_items(krate, module, item.id, |name, child, dedup_id| {
                if name == seg && seen.insert(dedup_id) {
                    next.push(child);
                }
                ControlFlow::Continue(())
            });
        }
    }
    next
}

fn visit_module_items<'a>(
    krate: &'a Crate,
    root_module: &'a Module,
    root_id: ItemId,
    mut emit: impl FnMut(&'a str, &'a Item, ItemId) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut visited_globs = HashSet::from([root_id]);
    let mut worklist = vec![root_module];
    let mut cursor = 0;
    while cursor < worklist.len() {
        let module = worklist[cursor];
        cursor += 1;
        let mut glob_targets = Vec::new();

        for child_id in &module.items {
            let Some(child) = krate.index.get(child_id) else {
                continue;
            };
            if let ItemKind::Use(import) = &child.inner {
                if import.is_glob {
                    if let Some(target_id) = import.id {
                        glob_targets.push(target_id);
                    }
                } else {
                    let resolved = import
                        .id
                        .and_then(|id| krate.index.get(&id))
                        .unwrap_or(child);
                    emit(&import.name, resolved, import.id.unwrap_or(child.id))?;
                }
            } else if let Some(name) = child.name.as_deref() {
                emit(name, child, child.id)?;
            }
        }

        for target_id in glob_targets {
            if !visited_globs.insert(target_id) {
                continue;
            }
            let Some(target) = krate.index.get(&target_id) else {
                continue;
            };
            match &target.inner {
                ItemKind::Module(glob_mod) => worklist.push(glob_mod),
                ItemKind::Enum(glob_enum) => {
                    for vid in &glob_enum.variants {
                        if let Some(v) = krate.index.get(vid)
                            && let Some(name) = v.name.as_deref()
                        {
                            emit(name, v, v.id)?;
                        }
                    }
                }
                ItemKind::Use(_)
                | ItemKind::Struct(_)
                | ItemKind::StructField(_)
                | ItemKind::Variant(_)
                | ItemKind::Union(_)
                | ItemKind::Function(_)
                | ItemKind::Trait(_)
                | ItemKind::TraitAlias(_)
                | ItemKind::Impl(_)
                | ItemKind::TypeAlias(_)
                | ItemKind::Constant(_)
                | ItemKind::Static(_)
                | ItemKind::Macro(_)
                | ItemKind::ProcMacro(_)
                | ItemKind::AssocConst(_)
                | ItemKind::AssocType(_)
                | ItemKind::ExternCrate(_)
                | ItemKind::ExternType
                | ItemKind::Primitive(_)
                | ItemKind::Unknown { tag: _ } => {}
            }
        }
    }
    ControlFlow::Continue(())
}

struct NearCandidate<'a> {
    suggestion: Suggestion,
    item: &'a Item,
}

fn suggest_names<'a>(
    krate: &'a Crate,
    candidate: &[String],
    parents: &[ResolvedItem<'a>],
) -> Vec<Suggestion> {
    if candidate.len() < 2 {
        return Vec::new();
    }
    let mut idx = candidate.len() - 1;
    let mut holders: Vec<&'a Item> = parents.iter().map(|r| r.item).collect();
    if holders.is_empty() {
        match krate.index.get(&krate.root) {
            Some(root) if root.name.as_deref() == candidate.first().map(String::as_str) => {
                holders.push(root);
            }
            Some(_) | None => return Vec::new(),
        }
        idx = 1;
        while idx + 1 < candidate.len() {
            let next = step_children(krate, &holders, &candidate[idx]);
            if next.is_empty() {
                break;
            }
            holders = next;
            idx += 1;
        }
    }
    let (target, tail) = (&candidate[idx], &candidate[idx + 1..]);
    let target_lower = target.to_ascii_lowercase();
    let target_len = target_lower.chars().count();
    let max_dist = (target_len / SUGGESTION_LEN_DIVISOR).clamp(1, MAX_SUGGESTION_DISTANCE);
    let prefix = candidate[..idx].join("::");
    let (mut remaining, mut matches) = (MAX_SUGGESTION_CANDIDATES, Vec::new());
    let mut consider = |name: &str, item: &'a Item| -> ControlFlow<()> {
        let Some(left) = remaining.checked_sub(1) else {
            return ControlFlow::Break(());
        };
        remaining = left;
        let ok = tail.is_empty()
            || matches!(item.inner, ItemKind::Module(_))
            || (tail.len() == 1
                && (!item.inner.impls().is_empty() || !item.inner.child_items().is_empty()));
        let cand_len = name.chars().count();
        if !ok || name == target || cand_len.abs_diff(target_len) > max_dist {
            return ControlFlow::Continue(());
        }
        let dist = strsim::damerau_levenshtein(&target_lower, &name.to_ascii_lowercase());
        if dist <= max_dist && dist < target_len.max(cand_len) {
            let exact = strsim::damerau_levenshtein(target, name);
            let mut path = format!("{prefix}::{name}");
            for seg in tail {
                let _ = write!(path, "::{seg}");
            }
            let suggestion = Suggestion { dist, exact, path };
            matches.push(NearCandidate { suggestion, item });
        }
        ControlFlow::Continue(())
    };
    let _ = holders.into_iter().try_for_each(|holder| {
        if let ItemKind::Module(module) = &holder.inner {
            visit_module_items(krate, module, holder.id, |n, i, _| consider(n, i))?;
        }
        if tail.is_empty() {
            visit_associated_items(krate, holder, &mut consider)?;
        }
        ControlFlow::Continue(())
    });
    matches.sort_by(|a, b| a.suggestion.cmp(&b.suggestion));
    if !tail.is_empty() {
        matches.truncate(MAX_MIDDLE_PROBES);
    }
    let mut seen = HashSet::new();
    matches
        .into_iter()
        .filter(|e| tail.is_empty() || tail_resolves_from(krate, e.item, tail))
        .filter(|e| seen.insert(e.suggestion.path.clone()))
        .take(MAX_SUGGESTIONS)
        .map(|e| e.suggestion)
        .collect()
}

fn tail_resolves_from(krate: &Crate, start: &Item, tail: &[String]) -> bool {
    let Some((last, mid)) = tail.split_last() else {
        return false;
    };
    let holders = walk_from(krate, start, mid);
    use ControlFlow as CF;
    let check = |n: &str, _: &Item| {
        if n == last {
            CF::Break(())
        } else {
            CF::Continue(())
        }
    };
    !step_children(krate, &holders, last).is_empty()
        || holders
            .into_iter()
            .any(|h| visit_associated_items(krate, h, check).is_break())
}

fn canonical_path_for_id(
    krate: &Crate,
    item: &Item,
    id_paths: Option<&HashMap<ItemId, String>>,
) -> String {
    if let Some(summary) = krate.paths.get(&item.id)
        && !summary.path.is_empty()
    {
        return summary.path.join("::");
    }
    let name = item
        .name
        .as_deref()
        .or(if let ItemKind::Use(imp) = &item.inner {
            Some(imp.name.as_str())
        } else {
            None
        });
    if let Some(name) = name {
        let mut best_owner: Option<(u8, String, ItemId)> = None;
        for (owner_id, owner) in &krate.index {
            let direct = owner.inner.child_items().contains(&item.id)
                || matches!(&owner.inner, ItemKind::Module(m) if m.items.contains(&item.id));
            let mut impl_rank: Option<u8> = None;
            if !direct {
                for imp_id in owner.inner.impls() {
                    if let Some(i) = krate.index.get(imp_id)
                        && let ItemKind::Impl(imp) = &i.inner
                        && imp.items.contains(&item.id)
                    {
                        let r = u8::from(imp.trait_path.is_some());
                        impl_rank = Some(impl_rank.map_or(r, |prev| prev.min(r)));
                    }
                }
            }
            let Some(rank) = (if direct { Some(0u8) } else { impl_rank }) else {
                continue;
            };
            let owner_path = id_paths
                .and_then(|paths| paths.get(owner_id).cloned())
                .or_else(|| {
                    krate
                        .paths
                        .get(owner_id)
                        .filter(|p| !p.path.is_empty())
                        .map(|p| p.path.join("::"))
                });
            let Some(owner_path) = owner_path else {
                continue;
            };
            let replace = match &best_owner {
                None => true,
                Some((best_rank, best_path, best_id)) => {
                    (rank, owner_path.as_str(), *owner_id)
                        < (*best_rank, best_path.as_str(), *best_id)
                }
            };
            if replace {
                best_owner = Some((rank, owner_path, *owner_id));
            }
        }
        if let Some((_, owner_path, _)) = best_owner {
            return format!("{owner_path}::{name}");
        }
        return name.to_owned();
    }
    format!("#{}", item.id)
}

fn visit_associated_items<'a>(
    krate: &'a Crate,
    parent: &'a Item,
    mut emit: impl FnMut(&'a str, &'a Item) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut emit_ids = |ids: &[ItemId]| -> ControlFlow<()> {
        for item in ids.iter().filter_map(|id| krate.index.get(id)) {
            if let Some(name) = item.name.as_deref() {
                emit(name, item)?;
            }
        }
        ControlFlow::Continue(())
    };
    let mut trait_impls = Vec::new();
    for id in parent.inner.impls() {
        if let Some(ItemKind::Impl(imp)) = krate.index.get(id).map(|i| &i.inner) {
            if imp.trait_path.is_none() {
                emit_ids(&imp.items)?;
            } else {
                trait_impls.push(&imp.items);
            }
        }
    }
    for items in trait_impls {
        emit_ids(items)?;
    }
    emit_ids(parent.inner.child_items())
}

fn render_methods_section(krate: &Crate, item: &Item, out: &mut String) {
    if let ItemKind::Trait(tr) = &item.inner {
        let lines: Vec<String> = tr
            .items
            .iter()
            .filter_map(|id| krate.index.get(id))
            .map(|member| inline_signature(krate, member))
            .collect();
        if !lines.is_empty() {
            let _ = writeln!(out, "\n## Associated Items\n");
            for line in lines {
                let _ = writeln!(out, "- `{line}`");
            }
        }
        return;
    }
    let impls = item.inner.impls();
    if !impls.is_empty() {
        render_impl_methods(krate, impls, out);
    }
}

fn inline_signature(krate: &Crate, item: &Item) -> String {
    render_signature(krate, item)
        .replace("\nwhere\n    ", " where ")
        .replace(",\n    ", ", ")
}

fn render_impl_methods(krate: &Crate, impl_ids: &[ItemId], out: &mut String) {
    let mut inherent_items = Vec::new();
    let mut trait_names = Vec::new();
    let mut seen_traits = HashSet::new();

    for impl_id in impl_ids {
        let Some(impl_item) = krate.index.get(impl_id) else {
            continue;
        };
        let ItemKind::Impl(imp) = &impl_item.inner else {
            continue;
        };
        if let Some(trait_path) = &imp.trait_path {
            if !imp.is_synthetic && imp.blanket_impl.is_none() {
                let rendered = format_path(trait_path);
                if seen_traits.insert(rendered.clone()) {
                    trait_names.push(rendered);
                }
            }
        } else {
            for member_id in &imp.items {
                if let Some(member) = krate.index.get(member_id) {
                    inherent_items.push(inline_signature(krate, member));
                }
            }
        }
    }

    if !inherent_items.is_empty() {
        let _ = writeln!(out, "\n## Methods\n");
        for sig in inherent_items {
            let _ = writeln!(out, "- `{sig}`");
        }
    }

    if !trait_names.is_empty() {
        trait_names.sort();
        let _ = writeln!(
            out,
            "\n## Trait Implementations\n\n{}",
            trait_names.join(", ")
        );
    }
}

fn render_signature(krate: &Crate, item: &Item) -> String {
    let vis = format_visibility(&item.visibility);
    let name = item.name.as_deref().unwrap_or("_");

    match &item.inner {
        ItemKind::Module(_) => format!("{vis}mod {name}"),
        ItemKind::Use(import) => {
            if import.is_glob {
                format!("{vis}use {}::*;", import.source)
            } else if import.source.ends_with(&format!("::{}", import.name))
                || import.source == import.name
            {
                format!("{vis}use {};", import.source)
            } else {
                format!("{vis}use {} as {};", import.source, import.name)
            }
        }
        ItemKind::Struct(st) => {
            let generics = format_generics(&st.generics);
            let where_clause = format_where_clause(&st.generics);
            match &st.kind {
                Lenient::Known(StructKind::Unit) => {
                    format!("{vis}struct {name}{generics}{where_clause};")
                }
                Lenient::Known(StructKind::Tuple(fields)) => {
                    format!(
                        "{vis}struct {name}{generics}({}){where_clause};",
                        format_tuple_fields(krate, fields)
                    )
                }
                Lenient::Known(StructKind::Plain {
                    fields,
                    has_stripped_fields,
                }) => {
                    let body = format_braced_items(
                        krate,
                        fields,
                        has_stripped_fields.then_some("/* private fields */"),
                    );
                    format!("{vis}struct {name}{generics}{where_clause} {body}")
                }
                Lenient::Unknown => format!("{vis}struct {name}{generics}{where_clause}"),
            }
        }
        ItemKind::StructField(ty) => format!("{vis}{name}: {}", format_type(ty)),
        ItemKind::Enum(en) => {
            let generics = format_generics(&en.generics);
            let where_clause = format_where_clause(&en.generics);
            let body = format_braced_items(
                krate,
                &en.variants,
                en.has_stripped_variants.then_some("/* ... */"),
            );
            format!("{vis}enum {name}{generics}{where_clause} {body}")
        }
        ItemKind::Variant(_) => render_variant_line(krate, item),
        ItemKind::Union(un) => {
            let generics = format_generics(&un.generics);
            let where_clause = format_where_clause(&un.generics);
            let body = format_braced_items(
                krate,
                &un.fields,
                un.has_stripped_fields.then_some("/* private fields */"),
            );
            format!("{vis}union {name}{generics}{where_clause} {body}")
        }
        ItemKind::Function(func) => format_function(&vis, name, func),
        ItemKind::Trait(tr) => {
            let unsafe_kw = if tr.is_unsafe { "unsafe " } else { "" };
            let auto_kw = if tr.is_auto { "auto " } else { "" };
            let generics = format_generics(&tr.generics);
            let supertraits = wrap_non_empty(": ", &format_bound_list(&tr.bounds), "");
            let where_clause = format_where_clause(&tr.generics);
            format!("{vis}{unsafe_kw}{auto_kw}trait {name}{generics}{supertraits}{where_clause}")
        }
        ItemKind::TraitAlias(alias) => format!(
            "{vis}trait {name}{} = {}{};",
            format_generics(&alias.generics),
            format_bound_list(&alias.params),
            format_where_clause(&alias.generics),
        ),
        ItemKind::Impl(imp) => {
            let unsafe_kw = if imp.is_unsafe { "unsafe " } else { "" };
            let generics = format_generics(&imp.generics);
            let where_clause = format_where_clause(&imp.generics);
            let target = format_type(&imp.for_type);
            match &imp.trait_path {
                Some(tr) => {
                    let neg = if imp.is_negative { "!" } else { "" };
                    format!(
                        "{unsafe_kw}impl{generics} {neg}{} for {target}{where_clause}",
                        format_path(tr)
                    )
                }
                None => format!("{unsafe_kw}impl{generics} {target}{where_clause}"),
            }
        }
        ItemKind::TypeAlias(alias) => format!(
            "{vis}type {name}{}{} = {};",
            format_generics(&alias.generics),
            format_where_clause(&alias.generics),
            format_type(&alias.ty),
        ),
        ItemKind::Constant(c) => {
            let rhs = wrap_non_empty(" = ", c.const_val.display(), "");
            format!("{vis}const {name}: {}{rhs};", format_type(&c.ty))
        }
        ItemKind::Static(st) => {
            let mut_kw = if st.is_mutable { "mut " } else { "" };
            format!("{vis}static {mut_kw}{name}: {};", format_type(&st.ty))
        }
        ItemKind::Macro(def) => def.clone(),
        ItemKind::ProcMacro(pm) => match pm.kind {
            Lenient::Known(MacroKind::Derive) if pm.helpers.is_empty() => {
                format!("#[derive({name})]")
            }
            Lenient::Known(MacroKind::Derive) => {
                format!("#[derive({name})] // helpers: {}", pm.helpers.join(", "))
            }
            Lenient::Known(MacroKind::Attr) => format!("#[{name}]"),
            Lenient::Known(MacroKind::Bang) | Lenient::Unknown => format!("{name}!(...)"),
        },
        ItemKind::AssocConst(ac) => {
            let rhs = wrap_non_empty(" = ", ac.value.as_deref().unwrap_or(""), "");
            format!("const {name}: {}{rhs};", format_type(&ac.ty))
        }
        ItemKind::AssocType(at) => {
            let generics_str = format_generics(&at.generics);
            let bound_str = wrap_non_empty(": ", &format_bound_list(&at.bounds), "");
            let eq = opt_suffix(at.ty.as_ref(), " = ", format_type);
            format!("type {name}{generics_str}{bound_str}{eq};")
        }
        ItemKind::ExternCrate(ec) => match &ec.rename {
            Some(alias) => format!("{vis}extern crate {} as {alias};", ec.name),
            None => format!("{vis}extern crate {};", ec.name),
        },
        ItemKind::ExternType => format!("{vis}extern type {name};"),
        ItemKind::Primitive(prim) => format!("primitive type {}", prim.name),
        ItemKind::Unknown { tag } => format!("{vis}{tag} {name}"),
    }
}

fn render_variant_line(krate: &Crate, item: &Item) -> String {
    let name = item.name.as_deref().unwrap_or("_");
    let ItemKind::Variant(variant) = &item.inner else {
        return name.to_owned();
    };
    let disc = opt_suffix(variant.discriminant.as_ref(), " = ", |d| {
        d.display().to_owned()
    });

    match &variant.kind {
        Lenient::Known(VariantKind::Plain) | Lenient::Unknown => format!("{name}{disc}"),
        Lenient::Known(VariantKind::Tuple(fields)) => {
            format!("{name}({}){disc}", format_tuple_fields(krate, fields))
        }
        Lenient::Known(VariantKind::Struct {
            fields,
            has_stripped_fields,
        }) => {
            let parts: Vec<String> = fields
                .iter()
                .filter_map(|id| krate.index.get(id))
                .map(|field| render_signature(krate, field))
                .collect();
            let suffix = if *has_stripped_fields { ", .." } else { "" };
            format!("{name} {{ {}{suffix} }}{disc}", parts.join(", "))
        }
    }
}

fn format_tuple_fields(krate: &Crate, fields: &[Option<ItemId>]) -> String {
    fields
        .iter()
        .map(|slot| match slot.and_then(|id| krate.index.get(&id)) {
            Some(field) => {
                let vis = format_visibility(&field.visibility);
                if let ItemKind::StructField(ty) = &field.inner {
                    format!("{vis}{}", format_type(ty))
                } else {
                    format!("{vis}_")
                }
            }
            None => "/* private */".to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_braced_items(krate: &Crate, ids: &[ItemId], stripped_note: Option<&str>) -> String {
    if ids.is_empty() && stripped_note.is_none() {
        return "{}".to_owned();
    }
    let mut out = String::from("{\n");
    for id in ids {
        if let Some(item) = krate.index.get(id) {
            let _ = writeln!(out, "    {},", render_signature(krate, item));
        }
    }
    if let Some(note) = stripped_note {
        let _ = writeln!(out, "    {note}");
    }
    out.push('}');
    out
}

fn opt_suffix<T>(opt: Option<&T>, prefix: &str, fmt: impl FnOnce(&T) -> String) -> String {
    opt.map_or_else(String::new, |v| format!("{prefix}{}", fmt(v)))
}

fn wrap_non_empty(prefix: &str, body: &str, suffix: &str) -> String {
    if body.is_empty() {
        String::new()
    } else {
        format!("{prefix}{body}{suffix}")
    }
}

fn format_fn_header(header: &FunctionHeader) -> String {
    let mut out = String::new();
    if header.is_const {
        out.push_str("const ");
    }
    if header.is_async {
        out.push_str("async ");
    }
    if header.is_unsafe {
        out.push_str("unsafe ");
    }
    if let Some(abi) = format_abi(&header.abi) {
        let _ = write!(out, "extern \"{abi}\" ");
    }
    out
}

fn format_fn_sig(sig: &FunctionSignature, fmt_param: impl Fn(&FnParam) -> String) -> String {
    let mut params: Vec<String> = sig.inputs.iter().map(fmt_param).collect();
    if sig.is_c_variadic {
        params.push("...".to_owned());
    }
    format!(
        "({}){}",
        params.join(", "),
        opt_suffix(sig.output.as_ref(), " -> ", format_type)
    )
}

fn format_function(vis: &str, name: &str, func: &Function) -> String {
    format!(
        "{vis}{}fn {name}{}{}{}",
        format_fn_header(&func.header),
        format_generics(&func.generics),
        format_fn_sig(&func.sig, format_fn_param),
        format_where_clause(&func.generics),
    )
}

fn format_abi(abi: &Lenient<Abi>) -> Option<String> {
    let Lenient::Known(known) = abi else {
        return None;
    };
    let (base, unwind) = match known {
        Abi::Rust => return None,
        Abi::Other(label) => return Some(label.clone()),
        Abi::C(u) => ("C", u.unwind),
        Abi::Cdecl(u) => ("cdecl", u.unwind),
        Abi::Stdcall(u) => ("stdcall", u.unwind),
        Abi::Fastcall(u) => ("fastcall", u.unwind),
        Abi::Aapcs(u) => ("aapcs", u.unwind),
        Abi::Win64(u) => ("win64", u.unwind),
        Abi::SysV64(u) => ("sysv64", u.unwind),
        Abi::System(u) => ("system", u.unwind),
    };
    Some(if unwind {
        format!("{base}-unwind")
    } else {
        base.to_owned()
    })
}

fn format_fn_param(param: &FnParam) -> String {
    if param.name == "self" {
        if let Lenient::Known(Type::Generic(g)) = &param.ty
            && g == "Self"
        {
            return "self".to_owned();
        }
        if let Lenient::Known(Type::BorrowedRef {
            lifetime,
            is_mutable,
            ty,
        }) = &param.ty
            && matches!(ty.as_ref(), Lenient::Known(Type::Generic(g)) if g == "Self")
        {
            let lt = lifetime
                .as_deref()
                .map(|l| format!("{l} "))
                .unwrap_or_default();
            let mut_kw = if *is_mutable { "mut " } else { "" };
            return format!("&{lt}{mut_kw}self");
        }
    }
    format!("{}: {}", param.name, format_type(&param.ty))
}

pub(crate) fn format_visibility(vis: &Lenient<Visibility>) -> String {
    match vis {
        Lenient::Known(Visibility::Public) => "pub ".to_owned(),
        Lenient::Known(Visibility::Crate) => "pub(crate) ".to_owned(),
        Lenient::Known(Visibility::Restricted { path }) => format!("pub(in {path}) "),
        Lenient::Known(Visibility::Default) | Lenient::Unknown => String::new(),
    }
}

fn format_generics(generics: &Generics) -> String {
    let visible: Vec<String> = generics
        .params
        .iter()
        .filter(|param| {
            !matches!(
                param.kind,
                Lenient::Known(GenericParamKind::Type {
                    is_synthetic: true,
                    bounds: _,
                    default: _,
                })
            )
        })
        .map(format_generic_param)
        .collect();
    wrap_non_empty("<", &visible.join(", "), ">")
}

fn format_generic_param(param: &GenericParam) -> String {
    match &param.kind {
        Lenient::Known(GenericParamKind::Lifetime { outlives }) => {
            format!(
                "{}{}",
                param.name,
                wrap_non_empty(": ", &outlives.join(" + "), "")
            )
        }
        Lenient::Known(GenericParamKind::Type {
            bounds,
            default,
            is_synthetic: _,
        }) => format!(
            "{}{}{}",
            param.name,
            wrap_non_empty(": ", &format_bound_list(bounds), ""),
            opt_suffix(default.as_ref(), " = ", format_type),
        ),
        Lenient::Known(GenericParamKind::Const { ty, default }) => format!(
            "const {}: {}{}",
            param.name,
            format_type(ty),
            opt_suffix(default.as_ref(), " = ", Clone::clone),
        ),
        Lenient::Unknown => param.name.clone(),
    }
}

fn format_where_clause(generics: &Generics) -> String {
    let preds: Vec<String> = generics
        .where_predicates
        .iter()
        .filter_map(format_where_predicate)
        .collect();
    wrap_non_empty("\nwhere\n    ", &preds.join(",\n    "), "")
}

fn format_where_predicate(pred: &Lenient<WherePredicate>) -> Option<String> {
    let Lenient::Known(known) = pred else {
        return None;
    };
    match known {
        WherePredicate::Bound {
            ty,
            bounds,
            generic_params,
        } => Some(format!(
            "{}{}: {}",
            format_hrtb(generic_params),
            format_type(ty),
            format_bound_list(bounds)
        )),
        WherePredicate::Lifetime { lifetime, outlives } => {
            Some(format!("{lifetime}: {}", outlives.join(" + ")))
        }
        WherePredicate::Eq { lhs, rhs } => {
            Some(format!("{} = {}", format_type(lhs), format_term(rhs)))
        }
    }
}

fn format_hrtb(params: &[GenericParam]) -> String {
    let names: Vec<String> = params.iter().map(format_generic_param).collect();
    wrap_non_empty("for<", &names.join(", "), "> ")
}

fn format_bound_list(bounds: &[Lenient<GenericBound>]) -> String {
    bounds
        .iter()
        .filter_map(format_bound)
        .collect::<Vec<_>>()
        .join(" + ")
}

fn format_bound(bound: &Lenient<GenericBound>) -> Option<String> {
    let Lenient::Known(known) = bound else {
        return None;
    };
    match known {
        GenericBound::TraitBound {
            trait_path,
            generic_params,
            modifier,
        } => {
            let mod_str = match modifier {
                Lenient::Known(TraitBoundModifier::Maybe) => "?",
                Lenient::Known(TraitBoundModifier::MaybeConst) => "~const ",
                Lenient::Known(TraitBoundModifier::None) | Lenient::Unknown => "",
            };
            Some(format!(
                "{}{mod_str}{}",
                format_hrtb(generic_params),
                format_path(trait_path)
            ))
        }
        GenericBound::Outlives(lifetime) => Some(lifetime.clone()),
        GenericBound::Use(args) => {
            let names: Vec<&str> = args
                .iter()
                .filter_map(|arg| match arg {
                    Lenient::Known(PreciseCapturingArg::Lifetime(s))
                    | Lenient::Known(PreciseCapturingArg::Param(s)) => Some(s.as_str()),
                    Lenient::Unknown => None,
                })
                .collect();
            Some(format!("use<{}>", names.join(", ")))
        }
    }
}

fn format_term(term: &Lenient<Term>) -> String {
    match term {
        Lenient::Known(Term::Type(ty)) => format_type(ty),
        Lenient::Known(Term::Constant(c)) => c.display().to_owned(),
        Lenient::Unknown => "_".to_owned(),
    }
}

fn format_path(path: &Path) -> String {
    match &path.args {
        Some(args) => format!("{}{}", path.path, format_generic_args(args)),
        None => path.path.clone(),
    }
}

fn format_generic_args(args: &Lenient<GenericArgs>) -> String {
    match args {
        Lenient::Known(GenericArgs::AngleBracketed { args, constraints }) => {
            let mut parts: Vec<String> = args.iter().map(format_generic_arg).collect();
            for constraint in constraints {
                parts.push(format_constraint(constraint));
            }
            wrap_non_empty("<", &parts.join(", "), ">")
        }
        Lenient::Known(GenericArgs::Parenthesized { inputs, output }) => {
            let ins: Vec<String> = inputs.iter().map(format_type).collect();
            format!(
                "({}){}",
                ins.join(", "),
                opt_suffix(output.as_ref(), " -> ", format_type)
            )
        }
        Lenient::Known(GenericArgs::ReturnTypeNotation) => "(..)".to_owned(),
        Lenient::Unknown => String::new(),
    }
}

fn format_generic_arg(arg: &Lenient<GenericArg>) -> String {
    match arg {
        Lenient::Known(GenericArg::Lifetime(lt)) => lt.clone(),
        Lenient::Known(GenericArg::Type(ty)) => format_type(ty),
        Lenient::Known(GenericArg::Const(c)) => c.display().to_owned(),
        Lenient::Known(GenericArg::Infer) | Lenient::Unknown => "_".to_owned(),
    }
}

fn format_constraint(constraint: &AssocItemConstraint) -> String {
    let args = constraint
        .args
        .as_deref()
        .map(format_generic_args)
        .unwrap_or_default();
    match &constraint.binding {
        Lenient::Known(AssocItemConstraintKind::Equality(term)) => {
            format!("{}{args} = {}", constraint.name, format_term(term))
        }
        Lenient::Known(AssocItemConstraintKind::Constraint(bounds)) => {
            format!("{}{args}: {}", constraint.name, format_bound_list(bounds))
        }
        Lenient::Unknown => format!("{}{args}", constraint.name),
    }
}

fn format_type(ty: &Lenient<Type>) -> String {
    let Lenient::Known(known) = ty else {
        return "_".to_owned();
    };
    match known {
        Type::ResolvedPath(path) => format_path(path),
        Type::DynTrait(dt) => {
            let mut parts: Vec<String> = dt
                .traits
                .iter()
                .map(|pt| {
                    format!(
                        "{}{}",
                        format_hrtb(&pt.generic_params),
                        format_path(&pt.trait_path)
                    )
                })
                .collect();
            if let Some(lt) = &dt.lifetime {
                parts.push(lt.clone());
            }
            format!("dyn {}", parts.join(" + "))
        }
        Type::Generic(name) | Type::Primitive(name) => name.clone(),
        Type::FunctionPointer(fp) => format!(
            "{}{}fn{}",
            format_hrtb(&fp.generic_params),
            format_fn_header(&fp.header),
            format_fn_sig(&fp.sig, |p| format_type(&p.ty)),
        ),
        Type::Tuple(elems) => {
            if elems.len() == 1 {
                format!("({},)", format_type(&elems[0]))
            } else {
                let parts: Vec<String> = elems.iter().map(format_type).collect();
                format!("({})", parts.join(", "))
            }
        }
        Type::Slice(elem) => format!("[{}]", format_type(elem)),
        Type::Array { elem, len } => format!("[{}; {len}]", format_type(elem)),
        Type::Pat { base, pat } => format!("{} is {pat}", format_type(base)),
        Type::ImplTrait(bounds) => format!("impl {}", format_bound_list(bounds)),
        Type::Infer => "_".to_owned(),
        Type::RawPointer { is_mutable, ty } => {
            let kind = if *is_mutable { "mut" } else { "const" };
            format!("*{kind} {}", format_type(ty))
        }
        Type::BorrowedRef {
            lifetime,
            is_mutable,
            ty,
        } => {
            let lt = lifetime
                .as_deref()
                .map(|l| format!("{l} "))
                .unwrap_or_default();
            let mut_kw = if *is_mutable { "mut " } else { "" };
            format!("&{lt}{mut_kw}{}", format_type(ty))
        }
        Type::QualifiedPath {
            name,
            args,
            self_type,
            trait_path,
        } => {
            let extra = args.as_deref().map(format_generic_args).unwrap_or_default();
            match trait_path {
                Some(tr) if !tr.path.is_empty() => format!(
                    "<{} as {}>::{name}{extra}",
                    format_type(self_type),
                    format_path(tr)
                ),
                Some(_) | None => format!("{}::{name}{extra}", format_type(self_type)),
            }
        }
    }
}
