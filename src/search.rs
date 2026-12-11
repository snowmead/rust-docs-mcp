//! In-memory token and fuzzy search index over parsed rustdoc [`Crate`] documents.
//!
//! [`Crate`]: crate::rustdoc::Crate

use crate::cache_tools::SourceParam;
use crate::domain::{CrateName, CrateVersion};
use crate::rustdoc::{Crate, Item, ItemId, ItemKind, LOCAL_CRATE_ID};
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use thiserror::Error;

/// Default maximum number of rows returned by [`SearchIndex::search`].
pub const DEFAULT_SEARCH_LIMIT: usize = 20;

const MAX_SEARCH_LIMIT: usize = 200;
const MAX_QUERY_TOKENS: usize = 16;
const MAX_SUMMARY_CHARS: usize = 120;

/// Errors produced when validating search parameters.
#[derive(Debug, Error)]
pub enum SearchError {
    /// Limit was zero.
    #[error("search limit must be at least 1")]
    InvalidLimit,
}

/// Wire parameters for the `search_items` tool (shared by MCP and CLI `call`).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct SearchItemsParams {
    /// Crate name on crates.io (for example `"serde"`).
    #[serde(rename = "crate")]
    pub crate_name: String,
    /// Exact version (`"1.0.219"`), semver requirement (`"^1.0"`), or `"latest"` (default: `"latest"`).
    pub version: Option<String>,
    /// Optional search query; omit to browse items matching filters.
    pub query: Option<String>,
    /// Matching mode: `"fuzzy"` (default) or `"exact"`.
    pub mode: Option<SearchMode>,
    /// Optional item kind filter (for example `"struct"`, `"fn"`, `"trait"`, `"enum"`, `"macro"`).
    pub kind: Option<ItemKindFilter>,
    /// Optional path prefix or module segment filter (for example `"serde::de"` or `"de"`).
    pub path: Option<String>,
    /// Maximum number of one-line rows to return (default: `20`, max: `200`).
    pub limit: Option<usize>,
    /// Optional explicit source (`registry`, `git`, or `path`) to search cached Git or Path entries.
    #[serde(default)]
    pub source: Option<SourceParam>,
    /// Optional workspace member name when searching a multi-crate Git or Path workspace.
    #[serde(default)]
    pub member: Option<String>,
    /// Explicit Cargo features matching a `cache_crate` feature build.
    #[serde(default)]
    pub features: Option<Vec<String>>,
    /// Disable default features (`--no-default-features`), matching a `cache_crate` build.
    #[serde(default)]
    pub no_default_features: Option<bool>,
    /// Enable all features (`--all-features`), matching a `cache_crate` build.
    #[serde(default)]
    pub all_features: Option<bool>,
}

/// Matching mode for [`SearchIndex::search`].
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[schemars(crate = "rmcp::schemars")]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    /// Rank exact, prefix, substring, token, and edit-distance fuzzy matches.
    #[default]
    Fuzzy,
    /// Match only exact, prefix, and substring tokens without edit-distance expansion.
    Exact,
}

/// Validated item kind filter normalized to [`Item::kind_tag`] labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(rename_all = "snake_case")]
pub enum ItemKindFilter {
    /// Rust module (`mod`).
    #[serde(alias = "mod")]
    Module,
    /// Public re-export (`pub use`).
    #[serde(
        rename = "re-export",
        alias = "re_export",
        alias = "reexport",
        alias = "use"
    )]
    ReExport,
    /// Struct definition.
    Struct,
    /// Struct field.
    #[serde(alias = "struct_field")]
    Field,
    /// Enum definition.
    Enum,
    /// Enum variant.
    Variant,
    /// Union definition.
    Union,
    /// Function or method.
    #[serde(alias = "function", alias = "method")]
    Fn,
    /// Trait definition.
    Trait,
    /// Trait alias.
    #[serde(alias = "trait alias")]
    TraitAlias,
    /// Type alias.
    #[serde(alias = "type_alias")]
    Type,
    /// Constant item.
    #[serde(alias = "constant")]
    Const,
    /// Static item.
    Static,
    /// Declarative macro (`macro_rules!`).
    Macro,
    /// Procedural macro.
    #[serde(alias = "proc macro")]
    ProcMacro,
    /// Associated constant.
    #[serde(alias = "assoc const")]
    AssocConst,
    /// Associated type.
    #[serde(alias = "assoc type")]
    AssocType,
    /// Extern crate declaration.
    #[serde(alias = "extern crate")]
    ExternCrate,
    /// Extern type declaration.
    #[serde(alias = "extern type")]
    ExternType,
    /// Primitive type.
    Primitive,
}

impl ItemKindFilter {
    /// Returns the matching [`Item::kind_tag`] label.
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Module => "module",
            Self::ReExport => "re-export",
            Self::Struct => "struct",
            Self::Field => "field",
            Self::Enum => "enum",
            Self::Variant => "variant",
            Self::Union => "union",
            Self::Fn => "fn",
            Self::Trait => "trait",
            Self::TraitAlias => "trait alias",
            Self::Type => "type",
            Self::Const => "const",
            Self::Static => "static",
            Self::Macro => "macro",
            Self::ProcMacro => "proc macro",
            Self::AssocConst => "assoc const",
            Self::AssocType => "assoc type",
            Self::ExternCrate => "extern crate",
            Self::ExternType => "extern type",
            Self::Primitive => "primitive",
        }
    }
}

/// Parameters for a search or browse query over [`SearchIndex`].
pub struct SearchQuery<'a> {
    /// Optional query text; `None` or blank browses items matching filters.
    pub query: Option<&'a str>,
    /// Fuzzy (default) or exact matching mode.
    pub mode: SearchMode,
    /// Optional item kind filter.
    pub kind: Option<ItemKindFilter>,
    /// Optional path prefix or segment filter.
    pub path_filter: Option<&'a str>,
    /// Maximum number of rows to return.
    pub limit: usize,
}

/// A single indexed item returned in [`SearchResults::hits`].
pub struct SearchEntry {
    /// Rustdoc item identifier.
    pub id: ItemId,
    /// Canonical `::`-joined item path.
    pub path: String,
    /// Short display kind label.
    pub kind: String,
    /// One-line documentation summary.
    pub summary: String,
    name_lower: String,
    path_lower: String,
}

/// Search output containing top rows and total matching item count.
pub struct SearchResults<'a> {
    /// Top rows capped by the query limit.
    pub hits: Vec<&'a SearchEntry>,
    /// Total matching items before truncation.
    pub total: usize,
}

/// Structured JSON output payload for the `search_items` MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct SearchOutput {
    /// Crate name.
    #[serde(rename = "crate")]
    pub crate_name: String,
    /// Resolved crate version.
    pub version: String,
    /// Trimmed query string when a search query was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Total number of matching items before truncation.
    pub total: usize,
    /// Top matching items up to the requested limit.
    pub hits: Vec<SearchHit>,
}

/// One matching item row inside [`SearchOutput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct SearchHit {
    /// Numeric rustdoc item ID.
    pub id: u32,
    /// Canonical public `::`-joined item path.
    pub path: String,
    /// Item kind tag (for example `"struct"`, `"fn"`, `"macro"`).
    pub kind: String,
    /// One-line documentation summary.
    pub summary: String,
}

impl SearchOutput {
    /// Builds a structured [`SearchOutput`] from [`SearchResults`].
    pub fn from_results(
        crate_name: &CrateName,
        version: &CrateVersion,
        query: Option<&str>,
        results: &SearchResults<'_>,
    ) -> Self {
        Self {
            crate_name: crate_name.as_str().to_owned(),
            version: version.to_string(),
            query: query
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .map(str::to_owned),
            total: results.total,
            hits: results
                .hits
                .iter()
                .map(|hit| SearchHit {
                    id: hit.id.as_u32(),
                    path: hit.path.clone(),
                    kind: hit.kind.clone(),
                    summary: hit.summary.clone(),
                })
                .collect(),
        }
    }
}

/// In-memory token and fuzzy index for a single parsed [`Crate`].
pub struct SearchIndex {
    entries: Vec<SearchEntry>,
    postings: HashMap<String, Vec<Posting>>,
    id_paths: HashMap<ItemId, String>,
}

impl SearchIndex {
    /// Builds an in-memory search index from `krate`.
    pub fn build(krate: &Crate, crate_name: &CrateName) -> Self {
        let (mut entries, id_paths) = collect_entries(krate, crate_name);
        entries.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.id.cmp(&b.id)));
        let mut postings: HashMap<String, Vec<Posting>> = HashMap::new();
        for (idx, entry) in entries.iter().enumerate() {
            let mut weights: HashMap<String, f32> = HashMap::new();
            let name = entry.path.rsplit("::").next().unwrap_or(&entry.path);
            let mut add = |text: &str, w: f32, whole: bool| {
                for_each_token(text, whole, |tok| {
                    if tok.len() >= 2 || whole {
                        weights
                            .entry(tok)
                            .and_modify(|v| *v = v.max(w))
                            .or_insert(w);
                    }
                });
            };
            add(name, 6.0, true);
            add(&entry.path, 3.0, false);
            add(&entry.summary, 1.0, false);
            for (token, weight) in weights {
                postings.entry(token).or_default().push(Posting {
                    entry_idx: idx as u32,
                    weight,
                });
            }
        }
        Self {
            entries,
            postings,
            id_paths,
        }
    }

    /// Returns the preferred public path for `id` if present in this index.
    pub fn path_for_id(&self, id: ItemId) -> Option<&str> {
        self.id_paths.get(&id).map(String::as_str)
    }

    /// Returns the map from indexed [`ItemId`]s to their preferred public paths.
    pub fn id_paths(&self) -> &HashMap<ItemId, String> {
        &self.id_paths
    }

    /// Runs a fuzzy, exact, or browse search against this index.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::InvalidLimit`] if `req.limit == 0`.
    pub fn search(&self, req: &SearchQuery<'_>) -> Result<SearchResults<'_>, SearchError> {
        if req.limit == 0 {
            return Err(SearchError::InvalidLimit);
        }
        let limit = req.limit.min(MAX_SEARCH_LIMIT);
        let path_filter = req
            .path_filter
            .map(|r| r.trim().trim_matches(':').to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let Some(query) = req.query.map(str::trim).filter(|q| !q.is_empty()) else {
            let matched: Vec<&SearchEntry> = self
                .entries
                .iter()
                .filter(|e| matches_filters(e, req.kind, path_filter.as_deref()))
                .collect();
            let total = matched.len();
            return Ok(SearchResults {
                hits: matched.into_iter().take(limit).collect(),
                total,
            });
        };

        let q_lower = query.to_ascii_lowercase();
        let mut q_tokens = Vec::new();
        for_each_token(query, false, |t| {
            if q_tokens.len() < MAX_QUERY_TOKENS && !q_tokens.contains(&t) {
                q_tokens.push(t);
            }
        });
        let tracked = q_tokens.len().min(64);
        let full_mask = if tracked == 64 {
            u64::MAX
        } else {
            (1u64 << tracked) - 1
        };
        let n_docs = self.entries.len().max(1) as f64;
        let mut scores: HashMap<u32, ScoreAcc> = HashMap::new();

        for (qi, qt) in q_tokens.iter().enumerate() {
            let bit = if qi < 64 { 1u64 << qi } else { 0 };
            let max_dist = if qt.len() <= 4 { 1 } else { 2 };
            for (tok, list) in &self.postings {
                let Some(factor) = token_match_factor(qt, tok, req.mode, max_dist) else {
                    continue;
                };
                let idf = (1.0 + n_docs / (list.len() as f64 + 0.5)).ln();
                for p in list {
                    let acc = scores.entry(p.entry_idx).or_insert(ScoreAcc {
                        score: 0.0,
                        mask: 0,
                    });
                    acc.score += f64::from(p.weight) * idf * factor;
                    acc.mask |= bit;
                }
            }
        }

        let mut ranked = Vec::new();
        for (idx, acc) in scores {
            let Some(e) = self.entries.get(idx as usize) else {
                continue;
            };
            if !matches_filters(e, req.kind, path_filter.as_deref()) {
                continue;
            }
            if req.mode == SearchMode::Exact
                && (acc.mask != full_mask
                    || (q_lower.contains("::") && !e.path_lower.contains(&q_lower)))
            {
                continue;
            }
            let boost = if e.name_lower == q_lower || e.path_lower == q_lower {
                100.0
            } else if e.name_lower.starts_with(&q_lower) {
                40.0
            } else if e.path_lower.contains(&q_lower) {
                25.0
            } else {
                0.0
            };
            let bonus = f64::from(u8::from(tracked > 1 && acc.mask == full_mask)) * 15.0
                + f64::from(u8::from(!matches!(
                    e.kind.as_str(),
                    "field" | "variant" | "re-export"
                )));
            ranked.push(ScoredEntry {
                idx,
                score: acc.score + boost + bonus,
            });
        }
        ranked.sort_by(|a, b| {
            let (ea, eb) = (&self.entries[a.idx as usize], &self.entries[b.idx as usize]);
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(Ordering::Equal)
                .then_with(|| ea.path.len().cmp(&eb.path.len()))
                .then_with(|| ea.path.cmp(&eb.path))
                .then_with(|| ea.id.cmp(&eb.id))
        });
        let total = ranked.len();
        let hits = ranked
            .into_iter()
            .take(limit)
            .map(|r| &self.entries[r.idx as usize])
            .collect();
        Ok(SearchResults { hits, total })
    }
}

/// Formats search results into compact one-line Markdown rows.
pub fn format_results(
    crate_name: &CrateName,
    version: &CrateVersion,
    query: Option<&str>,
    results: &SearchResults<'_>,
) -> String {
    let trimmed = query.map(str::trim).filter(|q| !q.is_empty());
    if results.hits.is_empty() {
        return match trimmed {
            Some(q) => format!("No items found in {crate_name} {version} matching `{q}`."),
            None => format!("No items found in {crate_name} {version}."),
        };
    }
    let label = trimmed.map_or_else(|| "items".to_owned(), |q| format!("search `{q}`"));
    let mut out = format!(
        "# {crate_name} {version} — {label} ({} of {})\n\n",
        results.hits.len(),
        results.total
    );
    for hit in &results.hits {
        let _ = write!(out, "- `{}` ({}, #{})", hit.path, hit.kind, hit.id);
        if !hit.summary.is_empty() {
            let _ = write!(out, " — {}", hit.summary);
        }
        out.push('\n');
    }
    out.trim_end().to_owned()
}

/// In-memory LRU cache of [`SearchIndex`] instances keyed by loaded [`Crate`] identity.
pub struct SearchCache {
    capacity: NonZeroUsize,
    entries: StdMutex<VecDeque<CachedIndex>>,
}

impl SearchCache {
    /// Creates an empty search index cache with the given capacity.
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            entries: StdMutex::new(VecDeque::new()),
        }
    }

    /// Returns a cached [`SearchIndex`] for `krate`, building it outside the lock on first use.
    pub fn get_or_build(&self, krate: &Arc<Crate>, crate_name: &CrateName) -> Arc<SearchIndex> {
        if let Some(hit) = self.lookup(Arc::as_ptr(krate)) {
            return hit;
        }
        let built = Arc::new(SearchIndex::build(krate, crate_name));
        self.insert(krate, built)
    }

    /// Returns a cached [`SearchIndex`] for `krate`, building it on a blocking worker thread on miss.
    ///
    /// # Errors
    ///
    /// Returns [`tokio::task::JoinError`] if the blocking build task panics or is cancelled.
    pub async fn get_or_build_async(
        &self,
        krate: Arc<Crate>,
        crate_name: CrateName,
    ) -> Result<Arc<SearchIndex>, tokio::task::JoinError> {
        if let Some(hit) = self.lookup(Arc::as_ptr(&krate)) {
            return Ok(hit);
        }
        let krate_for_build = Arc::clone(&krate);
        let built = tokio::task::spawn_blocking(move || {
            Arc::new(SearchIndex::build(&krate_for_build, &crate_name))
        })
        .await?;
        Ok(self.insert(&krate, built))
    }

    fn lookup(&self, ptr: *const Crate) -> Option<Arc<SearchIndex>> {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|e| e.krate.strong_count() > 0);
        let pos = guard
            .iter()
            .position(|e| std::ptr::eq(e.krate.as_ptr(), ptr))?;
        let entry = guard.remove(pos)?;
        let hit = Arc::clone(&entry.index);
        guard.push_back(entry);
        Some(hit)
    }

    fn insert(&self, krate: &Arc<Crate>, built: Arc<SearchIndex>) -> Arc<SearchIndex> {
        let ptr = Arc::as_ptr(krate);
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|e| e.krate.strong_count() > 0);
        if let Some(pos) = guard
            .iter()
            .position(|e| std::ptr::eq(e.krate.as_ptr(), ptr))
            && let Some(entry) = guard.remove(pos)
        {
            let hit = Arc::clone(&entry.index);
            guard.push_back(entry);
            return hit;
        }
        if guard.len() >= self.capacity.get() {
            guard.pop_front();
        }
        guard.push_back(CachedIndex {
            krate: Arc::downgrade(krate),
            index: Arc::clone(&built),
        });
        built
    }
}

struct CachedIndex {
    krate: Weak<Crate>,
    index: Arc<SearchIndex>,
}
#[derive(Clone, Copy)]
struct Posting {
    entry_idx: u32,
    weight: f32,
}
struct ScoreAcc {
    score: f64,
    mask: u64,
}
struct ScoredEntry {
    idx: u32,
    score: f64,
}

struct Collector<'a> {
    krate: &'a Crate,
    entries: Vec<SearchEntry>,
    seen: HashSet<(String, ItemId)>,
    id_paths: HashMap<ItemId, (bool, String)>,
    visited: HashSet<ItemId>,
    active_mods: HashSet<ItemId>,
    from_root: bool,
}

impl<'a> Collector<'a> {
    fn push(&mut self, item: &Item, name: &str, path: String, fallback: Option<&str>) {
        if matches!(item.inner, ItemKind::Impl(_)) || !self.seen.insert((path.clone(), item.id)) {
            return;
        }
        self.record_id_path(item.id, &path);
        self.entries.push(SearchEntry {
            id: item.id,
            name_lower: name.to_ascii_lowercase(),
            path_lower: path.to_ascii_lowercase(),
            path,
            kind: item.kind_tag().to_owned(),
            summary: summarize_docs(item.docs.as_deref())
                .or_else(|| fallback.map(str::to_owned))
                .unwrap_or_default(),
        });
    }

    fn record_id_path(&mut self, id: ItemId, candidate: &str) {
        let from_root = self.from_root;
        match self.id_paths.get_mut(&id) {
            Some((existing_root, existing_path)) => {
                if is_better_public_path(from_root, candidate, *existing_root, existing_path) {
                    *existing_root = from_root;
                    existing_path.clear();
                    existing_path.push_str(candidate);
                }
            }
            None => {
                self.id_paths.insert(id, (from_root, candidate.to_owned()));
            }
        }
    }

    fn descend(&mut self, item: &'a Item, name: &str, path: String) {
        self.push(item, name, path.clone(), None);
        if let ItemKind::Module(m) = &item.inner {
            self.visited.insert(item.id);
            if self.active_mods.insert(item.id) {
                self.walk_items(&m.items, &path);
                self.active_mods.remove(&item.id);
            }
            return;
        }
        if !self.visited.insert(item.id) {
            return;
        }
        self.push_named(item.inner.child_items(), &path);
        for imp_id in item.inner.impls() {
            if let Some(i) = self.krate.index.get(imp_id)
                && let ItemKind::Impl(imp) = &i.inner
                && imp.trait_path.is_none()
            {
                self.push_named(&imp.items, &path);
            }
        }
    }

    fn walk_items(&mut self, items: &'a [ItemId], prefix: &str) {
        for child_id in items {
            let Some(child) = self.krate.index.get(child_id) else {
                continue;
            };
            if let ItemKind::Use(imp) = &child.inner {
                if imp.is_glob {
                    if let Some(t) = imp.id.and_then(|id| self.krate.index.get(&id)) {
                        if let ItemKind::Module(gm) = &t.inner
                            && self.active_mods.insert(t.id)
                        {
                            self.walk_items(&gm.items, prefix);
                            self.active_mods.remove(&t.id);
                        } else if let ItemKind::Enum(en) = &t.inner {
                            self.push_named(&en.variants, prefix);
                        }
                    }
                } else {
                    let p = format!("{prefix}::{}", imp.name);
                    if let Some(t) = imp.id.and_then(|id| self.krate.index.get(&id)) {
                        self.descend(t, &imp.name, p);
                    } else {
                        self.push(
                            child,
                            &imp.name,
                            p,
                            Some(&format!("re-export of `{}`", imp.source)),
                        );
                    }
                }
            } else if let Some(cn) = child.name.as_deref() {
                self.descend(child, cn, format!("{prefix}::{cn}"));
            }
        }
    }

    fn push_named(&mut self, ids: &[ItemId], parent: &str) {
        for id in ids {
            if let Some(c) = self.krate.index.get(id)
                && let Some(n) = c.name.as_deref()
            {
                self.push(c, n, format!("{parent}::{n}"), None);
            }
        }
    }
}

fn collect_entries(
    krate: &Crate,
    crate_name: &CrateName,
) -> (Vec<SearchEntry>, HashMap<ItemId, String>) {
    let mut c = Collector {
        krate,
        entries: Vec::new(),
        seen: HashSet::new(),
        id_paths: HashMap::new(),
        visited: HashSet::new(),
        active_mods: HashSet::new(),
        from_root: true,
    };
    if let Some(root) = krate.index.get(&krate.root) {
        let name = root
            .name
            .as_deref()
            .map_or_else(|| crate_name.lib_ident(), str::to_owned);
        c.descend(root, &name, name.clone());
    }
    c.from_root = false;
    for (id, summary) in &krate.paths {
        if summary.crate_id == LOCAL_CRATE_ID
            && !c.visited.contains(id)
            && !summary.path.is_empty()
            && let Some(item) = krate.index.get(id)
            && let Some(name) = item
                .name
                .as_deref()
                .or_else(|| summary.path.last().map(String::as_str))
        {
            c.descend(item, name, summary.path.join("::"));
        }
    }
    let id_paths = c
        .id_paths
        .into_iter()
        .map(|(id, (_, path))| (id, path))
        .collect();
    (c.entries, id_paths)
}

fn is_better_public_path(cand_root: bool, cand: &str, existing_root: bool, existing: &str) -> bool {
    if cand_root != existing_root {
        return cand_root;
    }
    (cand.matches("::").count(), cand.len(), cand)
        < (existing.matches("::").count(), existing.len(), existing)
}

fn token_match_factor(qt: &str, tok: &str, mode: SearchMode, max_dist: usize) -> Option<f64> {
    if tok == qt {
        Some(1.0)
    } else if tok.starts_with(qt) {
        Some(0.75)
    } else if qt.len() >= 3 && tok.contains(qt) {
        Some(0.55)
    } else if mode == SearchMode::Fuzzy && qt.len() >= 3 && tok.len().abs_diff(qt.len()) <= max_dist
    {
        let dist = strsim::damerau_levenshtein(qt, tok);
        (dist > 0 && dist <= max_dist).then(|| 0.45 / dist as f64)
    } else {
        None
    }
}

fn matches_filters(entry: &SearchEntry, kind: Option<ItemKindFilter>, path: Option<&str>) -> bool {
    if kind.is_some_and(|expected| entry.kind != expected.tag()) {
        return false;
    }
    let Some(f) = path else {
        return true;
    };
    let p = entry.path_lower.as_str();
    p == f
        || p.strip_prefix(f).is_some_and(|r| r.starts_with("::"))
        || p.strip_suffix(f).is_some_and(|r| r.ends_with("::"))
        || p.match_indices(f).any(|(pos, _)| {
            pos >= 2 && p[..pos].ends_with("::") && p[pos + f.len()..].starts_with("::")
        })
}

fn for_each_token(text: &str, keep_whole: bool, mut emit: impl FnMut(String)) {
    if keep_whole && !text.is_empty() {
        emit(text.to_ascii_lowercase());
    }
    for chunk in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        let (mut start, mut prev) = (0, None::<char>);
        let mut iter = chunk.char_indices().peekable();
        while let Some((idx, curr)) = iter.next() {
            let next = iter.peek().map(|&(_, c)| c);
            if let Some(p) = prev
                && ((p.is_lowercase() && curr.is_uppercase())
                    || (p.is_uppercase()
                        && curr.is_uppercase()
                        && next.is_some_and(char::is_lowercase)))
            {
                emit(chunk[start..idx].to_ascii_lowercase());
                start = idx;
            }
            prev = Some(curr);
        }
        emit(chunk[start..].to_ascii_lowercase());
    }
}

fn summarize_docs(docs: Option<&str>) -> Option<String> {
    let mut in_fence = false;
    let line = docs?
        .lines()
        .find_map(|raw| {
            let t = raw.trim();
            if t.starts_with("```") {
                in_fence = !in_fence;
                return None;
            }
            (!in_fence && !t.is_empty() && !t.starts_with('#')).then_some(t)
        })
        .or_else(|| {
            docs?
                .lines()
                .map(|l| l.trim().trim_start_matches('#').trim())
                .find(|l| !l.is_empty())
        })?;
    let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_SUMMARY_CHARS {
        return Some(collapsed);
    }
    let truncated: String = collapsed.chars().take(MAX_SUMMARY_CHARS - 1).collect();
    Some(format!("{}…", truncated.trim_end()))
}
