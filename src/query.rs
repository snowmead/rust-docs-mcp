//! Rust item resolution and compact Markdown rendering over [`Crate`].
//!
//! [`Crate`]: crate::rustdoc::Crate

use crate::domain::{CrateName, CrateVersion, ItemPath};
use crate::rustdoc::{
    Abi, AssocItemConstraint, AssocItemConstraintKind, Crate, FnParam, Function, GenericArg,
    GenericArgs, GenericBound, GenericParam, GenericParamKind, Generics, Item, ItemId, ItemKind,
    Lenient, Path, PreciseCapturingArg, StructKind, Term, TraitBoundModifier, Type, VariantKind,
    Visibility, WherePredicate,
};
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt::Write as _;
use thiserror::Error;

/// Sections that [`render_item`] can include in its Markdown output.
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
}

impl IncludeSection {
    /// Returns the default sections included when the caller omits `include`.
    pub fn default_set() -> [Self; 3] {
        [Self::Signature, Self::Docs, Self::Methods]
    }
}

/// Errors produced when looking up an item in a parsed [`Crate`].
#[derive(Debug, Error)]
pub enum QueryError {
    /// No item in the crate matched the requested path.
    #[error("item `{path}` not found in crate `{crate_name}` {version}")]
    ItemNotFound {
        /// Requested crate name.
        crate_name: CrateName,
        /// Resolved crate version.
        version: CrateVersion,
        /// Requested item path.
        path: ItemPath,
    },
}

/// Resolved item reference alongside its canonical display path.
pub struct ResolvedItem<'a> {
    /// The resolved rustdoc item.
    pub item: &'a Item,
    /// Canonical `::`-joined path of the item.
    pub path: String,
}

/// Resolves `item_path` inside `krate`, supporting canonical paths, re-exports,
/// crate-root-omitted paths, and associated items (`Type::method`, `Enum::Variant`).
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
    let root_ident = krate
        .index
        .get(&krate.root)
        .and_then(|item| item.name.as_deref())
        .map(str::to_owned)
        .unwrap_or_else(|| crate_name.lib_ident());

    let candidates = build_candidate_paths(&root_ident, crate_name, item_path);
    for candidate in &candidates {
        if let Some(found) = lookup_exact(krate, candidate) {
            return Ok(found);
        }
    }

    for candidate in &candidates {
        if let Some((assoc_name, parent_segments)) = candidate.split_last()
            && !parent_segments.is_empty()
            && let Some(parent) = lookup_exact(krate, parent_segments)
            && let Some(member) = find_associated_item(krate, parent.item, assoc_name)
        {
            return Ok(ResolvedItem {
                item: member,
                path: format!("{}::{assoc_name}", parent.path),
            });
        }
    }

    Err(QueryError::ItemNotFound {
        crate_name: crate_name.clone(),
        version: version.clone(),
        path: item_path.clone(),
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
    let mut out = String::new();
    let kind = resolved.item.kind_tag();
    let _ = writeln!(
        out,
        "# {}\n\n*{kind} in {crate_name} {version}*",
        resolved.path
    );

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

fn build_candidate_paths(
    root_ident: &str,
    crate_name: &CrateName,
    item_path: &ItemPath,
) -> Vec<Vec<String>> {
    let raw = item_path.segments();
    let mut candidates = vec![raw.to_vec()];

    if let Some((first, rest)) = raw.split_first() {
        let first_ident = first.replace('-', "_");
        if first_ident == root_ident && first != root_ident {
            let mut normalized = Vec::with_capacity(raw.len());
            normalized.push(root_ident.to_owned());
            normalized.extend(rest.iter().cloned());
            candidates.push(normalized);
        }
        if first_ident != root_ident && first != crate_name.as_str() {
            let mut prefixed = Vec::with_capacity(raw.len() + 1);
            prefixed.push(root_ident.to_owned());
            prefixed.extend(raw.iter().cloned());
            candidates.push(prefixed);
        }
    }
    candidates
}

fn lookup_exact<'a>(krate: &'a Crate, segments: &[String]) -> Option<ResolvedItem<'a>> {
    let mut best: Option<ResolvedItem<'a>> = None;
    for (id, summary) in &krate.paths {
        if summary.path.as_slice() == segments
            && let Some(item) = krate.index.get(id)
        {
            let found = ResolvedItem {
                item,
                path: summary.path.join("::"),
            };
            if summary.crate_id == 0 {
                return Some(found);
            }
            best = Some(found);
        }
    }
    best.or_else(|| walk_module_path(krate, segments))
}

fn walk_module_path<'a>(krate: &'a Crate, segments: &[String]) -> Option<ResolvedItem<'a>> {
    let root_item = krate.index.get(&krate.root)?;
    let root_name = root_item.name.as_deref()?;
    let (first, rest) = segments.split_first()?;
    if first != root_name {
        return None;
    }
    if rest.is_empty() {
        return Some(ResolvedItem {
            item: root_item,
            path: root_name.to_owned(),
        });
    }

    let mut current = root_item;
    let mut visited = HashSet::from([current.id]);

    for (idx, seg) in rest.iter().enumerate() {
        let ItemKind::Module(module) = &current.inner else {
            return None;
        };
        let mut next_item: Option<&'a Item> = None;
        let mut fallback_use: Option<&'a Item> = None;

        for child_id in &module.items {
            let Some(child) = krate.index.get(child_id) else {
                continue;
            };
            if let ItemKind::Use(import) = &child.inner {
                if !import.is_glob && import.name == *seg {
                    if let Some(target_id) = import.id
                        && let Some(target) = krate.index.get(&target_id)
                    {
                        next_item = Some(target);
                        break;
                    }
                    fallback_use = Some(child);
                }
            } else if child.name.as_deref() == Some(seg.as_str()) {
                next_item = Some(child);
                break;
            }
        }

        let chosen = next_item.or(fallback_use)?;
        if idx + 1 == rest.len() {
            return Some(ResolvedItem {
                item: chosen,
                path: segments.join("::"),
            });
        }
        if !visited.insert(chosen.id) {
            return None;
        }
        current = chosen;
    }
    None
}

fn find_associated_item<'a>(krate: &'a Crate, parent: &'a Item, name: &str) -> Option<&'a Item> {
    match &parent.inner {
        ItemKind::Trait(tr) => tr
            .items
            .iter()
            .filter_map(|id| krate.index.get(id))
            .find(|item| item.name.as_deref() == Some(name)),
        ItemKind::Struct(st) => find_in_impls(krate, &st.impls, name),
        ItemKind::Union(un) => find_in_impls(krate, &un.impls, name),
        ItemKind::Primitive(prim) => find_in_impls(krate, &prim.impls, name),
        ItemKind::Enum(en) => en
            .variants
            .iter()
            .filter_map(|id| krate.index.get(id))
            .find(|item| item.name.as_deref() == Some(name))
            .or_else(|| find_in_impls(krate, &en.impls, name)),
        ItemKind::Module(_)
        | ItemKind::Use(_)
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
        | ItemKind::ExternCrate(_)
        | ItemKind::ExternType
        | ItemKind::Unknown { tag: _ } => None,
    }
}

fn find_in_impls<'a>(krate: &'a Crate, impl_ids: &[ItemId], name: &str) -> Option<&'a Item> {
    for inherent_only in [true, false] {
        for impl_id in impl_ids {
            let Some(impl_item) = krate.index.get(impl_id) else {
                continue;
            };
            let ItemKind::Impl(imp) = &impl_item.inner else {
                continue;
            };
            if inherent_only && imp.trait_path.is_some() {
                continue;
            }
            if let Some(found) = imp
                .items
                .iter()
                .filter_map(|id| krate.index.get(id))
                .find(|item| item.name.as_deref() == Some(name))
            {
                return Some(found);
            }
        }
    }
    None
}

fn render_methods_section(krate: &Crate, item: &Item, out: &mut String) {
    match &item.inner {
        ItemKind::Struct(st) => render_impl_methods(krate, &st.impls, out),
        ItemKind::Enum(en) => render_impl_methods(krate, &en.impls, out),
        ItemKind::Union(un) => render_impl_methods(krate, &un.impls, out),
        ItemKind::Primitive(prim) => render_impl_methods(krate, &prim.impls, out),
        ItemKind::Trait(tr) => {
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
        }
        ItemKind::Module(_)
        | ItemKind::Use(_)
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
        | ItemKind::ExternCrate(_)
        | ItemKind::ExternType
        | ItemKind::Unknown { tag: _ } => {}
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
                    let body = format_plain_fields(krate, fields, *has_stripped_fields);
                    format!("{vis}struct {name}{generics}{where_clause} {body}")
                }
                Lenient::Unknown => format!("{vis}struct {name}{generics}{where_clause}"),
            }
        }
        ItemKind::StructField(ty) => format!("{vis}{name}: {}", format_type(ty)),
        ItemKind::Enum(en) => {
            let generics = format_generics(&en.generics);
            let where_clause = format_where_clause(&en.generics);
            let mut body = String::from("{\n");
            for variant_id in &en.variants {
                if let Some(variant) = krate.index.get(variant_id) {
                    let _ = writeln!(body, "    {},", render_variant_line(krate, variant));
                }
            }
            if en.has_stripped_variants {
                body.push_str("    /* ... */\n");
            }
            body.push('}');
            format!("{vis}enum {name}{generics}{where_clause} {body}")
        }
        ItemKind::Variant(_) => render_variant_line(krate, item),
        ItemKind::Union(un) => {
            let generics = format_generics(&un.generics);
            let where_clause = format_where_clause(&un.generics);
            let body = format_plain_fields(krate, &un.fields, un.has_stripped_fields);
            format!("{vis}union {name}{generics}{where_clause} {body}")
        }
        ItemKind::Function(func) => format_function(&vis, name, func),
        ItemKind::Trait(tr) => {
            let unsafe_kw = if tr.is_unsafe { "unsafe " } else { "" };
            let auto_kw = if tr.is_auto { "auto " } else { "" };
            let generics = format_generics(&tr.generics);
            let bounds = format_bound_list(&tr.bounds);
            let supertraits = if bounds.is_empty() {
                String::new()
            } else {
                format!(": {bounds}")
            };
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
            let rhs = c
                .const_val
                .value
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(c.const_val.expr.as_str());
            if rhs.is_empty() {
                format!("{vis}const {name}: {};", format_type(&c.ty))
            } else {
                format!("{vis}const {name}: {} = {rhs};", format_type(&c.ty))
            }
        }
        ItemKind::Static(st) => {
            let mut_kw = if st.is_mutable { "mut " } else { "" };
            format!("{vis}static {mut_kw}{name}: {};", format_type(&st.ty))
        }
        ItemKind::Macro(def) => def.clone(),
        ItemKind::ProcMacro(pm) => match pm.kind.as_str() {
            "derive" if pm.helpers.is_empty() => format!("#[derive({name})]"),
            "derive" => format!("#[derive({name})] // helpers: {}", pm.helpers.join(", ")),
            "attr" => format!("#[{name}]"),
            _ => format!("{name}!(...)"),
        },
        ItemKind::AssocConst(ac) => match ac.value.as_deref() {
            Some(val) if !val.is_empty() => {
                format!("const {name}: {} = {val};", format_type(&ac.ty))
            }
            Some(_) | None => format!("const {name}: {};", format_type(&ac.ty)),
        },
        ItemKind::AssocType(at) => {
            let generics_str = format_generics(&at.generics);
            let b = format_bound_list(&at.bounds);
            let bound_str = if b.is_empty() {
                String::new()
            } else {
                format!(": {b}")
            };
            let eq = match &at.ty {
                Some(t) => format!(" = {}", format_type(t)),
                None => String::new(),
            };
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
    let disc = variant
        .discriminant
        .as_ref()
        .map(|d| {
            format!(
                " = {}",
                if d.value.is_empty() {
                    &d.expr
                } else {
                    &d.value
                }
            )
        })
        .unwrap_or_default();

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
                .map(|field| {
                    let fname = field.name.as_deref().unwrap_or("_");
                    if let ItemKind::StructField(ty) = &field.inner {
                        format!("{fname}: {}", format_type(ty))
                    } else {
                        fname.to_owned()
                    }
                })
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

fn format_plain_fields(krate: &Crate, fields: &[ItemId], has_stripped_fields: bool) -> String {
    if fields.is_empty() && !has_stripped_fields {
        return "{}".to_owned();
    }
    let mut out = String::from("{\n");
    for field_id in fields {
        if let Some(field) = krate.index.get(field_id) {
            let _ = writeln!(out, "    {},", render_signature(krate, field));
        }
    }
    if has_stripped_fields {
        out.push_str("    /* private fields */\n");
    }
    out.push('}');
    out
}

fn format_function(vis: &str, name: &str, func: &Function) -> String {
    let mut prefix = String::from(vis);
    if func.header.is_const {
        prefix.push_str("const ");
    }
    if func.header.is_async {
        prefix.push_str("async ");
    }
    if func.header.is_unsafe {
        prefix.push_str("unsafe ");
    }
    if let Some(abi) = format_abi(&func.header.abi) {
        let _ = write!(prefix, "extern \"{abi}\" ");
    }
    let mut params: Vec<String> = func.sig.inputs.iter().map(format_fn_param).collect();
    if func.sig.is_c_variadic {
        params.push("...".to_owned());
    }
    let ret = match &func.sig.output {
        Some(ty) => format!(" -> {}", format_type(ty)),
        None => String::new(),
    };
    format!(
        "{prefix}fn {name}{}({}){ret}{}",
        format_generics(&func.generics),
        params.join(", "),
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
        Abi::C { unwind } => ("C", *unwind),
        Abi::Cdecl { unwind } => ("cdecl", *unwind),
        Abi::Stdcall { unwind } => ("stdcall", *unwind),
        Abi::Fastcall { unwind } => ("fastcall", *unwind),
        Abi::Aapcs { unwind } => ("aapcs", *unwind),
        Abi::Win64 { unwind } => ("win64", *unwind),
        Abi::SysV64 { unwind } => ("sysv64", *unwind),
        Abi::System { unwind } => ("system", *unwind),
    };
    Some(if unwind {
        format!("{base}-unwind")
    } else {
        base.to_owned()
    })
}

fn format_fn_param(param: &FnParam) -> String {
    if param.name == "self" {
        return match &param.ty {
            Lenient::Known(Type::Generic(g)) if g == "Self" => "self".to_owned(),
            Lenient::Known(Type::BorrowedRef {
                lifetime,
                is_mutable,
                ty,
            }) if matches!(ty.as_ref(), Lenient::Known(Type::Generic(g)) if g == "Self") => {
                let lt = lifetime
                    .as_deref()
                    .map(|l| format!("{l} "))
                    .unwrap_or_default();
                let mut_kw = if *is_mutable { "mut " } else { "" };
                format!("&{lt}{mut_kw}self")
            }
            _ => format!("self: {}", format_type(&param.ty)),
        };
    }
    format!("{}: {}", param.name, format_type(&param.ty))
}

fn format_visibility(vis: &Lenient<Visibility>) -> String {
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
    if visible.is_empty() {
        String::new()
    } else {
        format!("<{}>", visible.join(", "))
    }
}

fn format_generic_param(param: &GenericParam) -> String {
    match &param.kind {
        Lenient::Known(GenericParamKind::Lifetime { outlives }) => {
            if outlives.is_empty() {
                param.name.clone()
            } else {
                format!("{}: {}", param.name, outlives.join(" + "))
            }
        }
        Lenient::Known(GenericParamKind::Type {
            bounds,
            default,
            is_synthetic: _,
        }) => {
            let mut out = param.name.clone();
            let b = format_bound_list(bounds);
            if !b.is_empty() {
                let _ = write!(out, ": {b}");
            }
            if let Some(def) = default {
                let _ = write!(out, " = {}", format_type(def));
            }
            out
        }
        Lenient::Known(GenericParamKind::Const { ty, default }) => {
            let mut out = format!("const {}: {}", param.name, format_type(ty));
            if let Some(def) = default {
                let _ = write!(out, " = {def}");
            }
            out
        }
        Lenient::Unknown => param.name.clone(),
    }
}

fn format_where_clause(generics: &Generics) -> String {
    let preds: Vec<String> = generics
        .where_predicates
        .iter()
        .filter_map(format_where_predicate)
        .collect();
    if preds.is_empty() {
        String::new()
    } else {
        format!("\nwhere\n    {}", preds.join(",\n    "))
    }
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
    if params.is_empty() {
        String::new()
    } else {
        let names: Vec<String> = params.iter().map(format_generic_param).collect();
        format!("for<{}> ", names.join(", "))
    }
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
        Lenient::Known(Term::Constant(c)) => c.value.as_deref().unwrap_or(&c.expr).to_owned(),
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
            if parts.is_empty() {
                String::new()
            } else {
                format!("<{}>", parts.join(", "))
            }
        }
        Lenient::Known(GenericArgs::Parenthesized { inputs, output }) => {
            let ins: Vec<String> = inputs.iter().map(format_type).collect();
            let ret = match output {
                Some(ty) => format!(" -> {}", format_type(ty)),
                None => String::new(),
            };
            format!("({}){ret}", ins.join(", "))
        }
        Lenient::Known(GenericArgs::ReturnTypeNotation) => "(..)".to_owned(),
        Lenient::Unknown => String::new(),
    }
}

fn format_generic_arg(arg: &Lenient<GenericArg>) -> String {
    match arg {
        Lenient::Known(GenericArg::Lifetime(lt)) => lt.clone(),
        Lenient::Known(GenericArg::Type(ty)) => format_type(ty),
        Lenient::Known(GenericArg::Const(c)) => c.value.as_deref().unwrap_or(&c.expr).to_owned(),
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
        Type::FunctionPointer(fp) => {
            let hrtb = format_hrtb(&fp.generic_params);
            let unsafe_kw = if fp.header.is_unsafe { "unsafe " } else { "" };
            let abi = format_abi(&fp.header.abi)
                .map(|label| format!("extern \"{label}\" "))
                .unwrap_or_default();
            let mut ins: Vec<String> = fp.sig.inputs.iter().map(|p| format_type(&p.ty)).collect();
            if fp.sig.is_c_variadic {
                ins.push("...".to_owned());
            }
            let ret = match &fp.sig.output {
                Some(out) => format!(" -> {}", format_type(out)),
                None => String::new(),
            };
            format!("{hrtb}{unsafe_kw}{abi}fn({}){ret}", ins.join(", "))
        }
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
