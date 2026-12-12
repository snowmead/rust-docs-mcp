//! Lenient rustdoc JSON model and decoder covering format versions from v46 onward.
//!
//! Only the fields required for item lookup, signatures, docs, and methods are
//! deserialized. Unknown fields and unknown future enum variants are skipped so
//! every format version served by docs.rs parses without pinning `rustdoc-types`.

use ruzstd::decoding::StreamingDecoder;
use ruzstd::decoding::errors::FrameDecoderError;
use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use thiserror::Error;

/// Zstandard frame magic bytes (`0xFD2FB528` little-endian).
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Upper bound on a decompressed rustdoc JSON payload (512 MiB).
const MAX_JSON_BYTES: u64 = 512 * 1024 * 1024;

/// Rustdoc `crate_id` for items defined in the local crate.
pub(crate) const LOCAL_CRATE_ID: u32 = 0;

/// Errors produced when decoding or parsing rustdoc JSON.
#[derive(Debug, Error)]
pub enum RustdocError {
    /// Zstandard frame header decoding failed.
    #[error("failed to initialize zstd decoder: {0}")]
    DecompressInit(#[from] FrameDecoderError),
    /// Zstandard stream decompression failed.
    #[error("failed to decompress zstd rustdoc JSON: {0}")]
    DecompressRead(#[from] std::io::Error),
    /// The decompressed payload exceeded the safety limit.
    #[error("rustdoc JSON payload exceeded {limit_bytes} bytes")]
    TooLarge {
        /// Configured byte ceiling.
        limit_bytes: u64,
    },
    /// JSON deserialization failed.
    #[error("failed to parse rustdoc JSON: {0}")]
    Parse(#[from] serde_json::Error),
}

/// An opaque rustdoc item identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(transparent)]
pub struct ItemId {
    raw: u32,
}

impl ItemId {
    /// Creates an [`ItemId`] from its numeric rustdoc identifier.
    pub const fn new(raw: u32) -> Self {
        Self { raw }
    }

    /// Returns the numeric rustdoc identifier.
    pub const fn as_u32(self) -> u32 {
        self.raw
    }
}

impl fmt::Display for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.raw)
    }
}

/// Source file location of an item in rustdoc JSON.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Span {
    /// Source file path recorded by rustdoc (crate-relative for local items).
    pub filename: String,
    begin: [usize; 2],
    end: [usize; 2],
}

impl Span {
    /// Returns the 1-based starting line number.
    pub const fn start_line(&self) -> usize {
        self.begin[0]
    }

    /// Returns the 1-based ending line number.
    pub const fn end_line(&self) -> usize {
        self.end[0]
    }
}

/// Wrapper that absorbs unrecognized future rustdoc enum variants as [`Lenient::Unknown`].
#[derive(Debug, Clone, Default)]
pub(crate) enum Lenient<T> {
    Known(T),
    #[default]
    Unknown,
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Lenient<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw<T> {
            Known(T),
            Unknown(IgnoredAny),
        }
        Ok(match Raw::<T>::deserialize(deserializer)? {
            Raw::Known(value) => Self::Known(value),
            Raw::Unknown(_) => Self::Unknown,
        })
    }
}

/// Top-level rustdoc JSON crate document.
#[derive(Debug, Clone, Deserialize)]
pub struct Crate {
    /// Identifier of the root module item.
    pub root: ItemId,
    /// Rustdoc JSON format version.
    #[serde(default)]
    pub format_version: u32,
    /// All indexed items in this crate.
    pub index: HashMap<ItemId, Item>,
    /// Canonical item paths keyed by item identifier.
    #[serde(default)]
    pub paths: HashMap<ItemId, ItemSummary>,
}

/// Rustdoc item kind tag stored in [`Crate::paths`] summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SummaryKind {
    Module,
    ExternCrate,
    Use,
    Struct,
    StructField,
    Union,
    Enum,
    Variant,
    Function,
    TypeAlias,
    Constant,
    Trait,
    TraitAlias,
    Impl,
    Static,
    ExternType,
    Macro,
    ProcAttribute,
    ProcDerive,
    AssocConst,
    AssocType,
    Primitive,
    Keyword,
    Attribute,
}

/// Summary path entry from [`Crate::paths`].
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ItemSummary {
    /// Crate id (`0` is the local crate).
    pub crate_id: u32,
    /// Path segments from the crate root.
    pub path: Vec<String>,
    /// Rustdoc item kind tag when present in `paths`.
    pub(crate) kind: Lenient<SummaryKind>,
}

/// A single item entry inside [`Crate::index`].
#[derive(Debug, Clone, Deserialize)]
pub struct Item {
    /// Identifier of this item.
    pub id: ItemId,
    /// Item name (`None` for impls and `use` imports).
    pub name: Option<String>,
    /// Source location of this item, when available.
    pub span: Option<Span>,
    /// Visibility modifier.
    #[serde(default)]
    pub(crate) visibility: Lenient<Visibility>,
    /// Rendered Markdown doc comments.
    pub docs: Option<String>,
    /// Kind-specific payload.
    pub(crate) inner: ItemKind,
}

impl Item {
    /// Returns a short display label for this item's kind.
    pub fn kind_tag(&self) -> &str {
        match &self.inner {
            ItemKind::Module(_) => "module",
            ItemKind::Use(_) => "re-export",
            ItemKind::Struct(_) => "struct",
            ItemKind::StructField(_) => "field",
            ItemKind::Enum(_) => "enum",
            ItemKind::Variant(_) => "variant",
            ItemKind::Union(_) => "union",
            ItemKind::Function(_) => "fn",
            ItemKind::Trait(_) => "trait",
            ItemKind::TraitAlias(_) => "trait alias",
            ItemKind::Impl(_) => "impl",
            ItemKind::TypeAlias(_) => "type",
            ItemKind::Constant(_) => "const",
            ItemKind::Static(_) => "static",
            ItemKind::Macro(_) => "macro",
            ItemKind::ProcMacro(_) => "proc macro",
            ItemKind::AssocConst(_) => "assoc const",
            ItemKind::AssocType(_) => "assoc type",
            ItemKind::ExternCrate(_) => "extern crate",
            ItemKind::ExternType => "extern type",
            ItemKind::Primitive(_) => "primitive",
            ItemKind::Unknown { tag } => tag.as_str(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Visibility {
    Public,
    Default,
    Crate,
    Restricted {
        #[serde(default)]
        path: String,
    },
}

#[derive(Debug, Clone)]
pub(crate) enum ItemKind {
    Module(Module),
    Use(Use),
    Struct(Struct),
    StructField(Lenient<Type>),
    Enum(Enum),
    Variant(Variant),
    Union(Union),
    Function(Function),
    Trait(Trait),
    TraitAlias(TraitAlias),
    Impl(Impl),
    TypeAlias(TypeAlias),
    Constant(ConstantItem),
    Static(Static),
    Macro(String),
    ProcMacro(ProcMacro),
    AssocConst(AssocConst),
    AssocType(AssocType),
    ExternCrate(ExternCrate),
    ExternType,
    Primitive(Primitive),
    Unknown { tag: String },
}

impl ItemKind {
    /// Returns direct named child items (trait items, enum variants, plain struct/union fields).
    pub(crate) fn child_items(&self) -> &[ItemId] {
        if let Self::Trait(tr) = self {
            &tr.items
        } else if let Self::Enum(en) = self {
            &en.variants
        } else if let Self::Struct(st) = self
            && let Lenient::Known(StructKind::Plain {
                fields,
                has_stripped_fields: _,
            }) = &st.kind
        {
            fields
        } else if let Self::Union(un) = self {
            &un.fields
        } else {
            &[]
        }
    }

    pub(crate) fn impls(&self) -> &[ItemId] {
        match self {
            Self::Struct(st) => &st.impls,
            Self::Enum(en) => &en.impls,
            Self::Union(un) => &un.impls,
            Self::Primitive(prim) => &prim.impls,
            Self::Module(_)
            | Self::Use(_)
            | Self::StructField(_)
            | Self::Variant(_)
            | Self::Function(_)
            | Self::Trait(_)
            | Self::TraitAlias(_)
            | Self::Impl(_)
            | Self::TypeAlias(_)
            | Self::Constant(_)
            | Self::Static(_)
            | Self::Macro(_)
            | Self::ProcMacro(_)
            | Self::AssocConst(_)
            | Self::AssocType(_)
            | Self::ExternCrate(_)
            | Self::ExternType
            | Self::Unknown { tag: _ } => &[],
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Module {
    pub items: Vec<ItemId>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Use {
    pub source: String,
    pub name: String,
    pub id: Option<ItemId>,
    pub is_glob: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Struct {
    pub kind: Lenient<StructKind>,
    pub generics: Generics,
    pub impls: Vec<ItemId>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StructKind {
    Unit,
    Tuple(Vec<Option<ItemId>>),
    Plain {
        #[serde(default)]
        fields: Vec<ItemId>,
        #[serde(default)]
        has_stripped_fields: bool,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Enum {
    pub generics: Generics,
    pub has_stripped_variants: bool,
    pub variants: Vec<ItemId>,
    pub impls: Vec<ItemId>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Variant {
    pub kind: Lenient<VariantKind>,
    pub discriminant: Option<Constant>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VariantKind {
    Plain,
    Tuple(Vec<Option<ItemId>>),
    Struct {
        #[serde(default)]
        fields: Vec<ItemId>,
        #[serde(default)]
        has_stripped_fields: bool,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Union {
    pub generics: Generics,
    pub has_stripped_fields: bool,
    pub fields: Vec<ItemId>,
    pub impls: Vec<ItemId>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Function {
    pub sig: FunctionSignature,
    pub generics: Generics,
    pub header: FunctionHeader,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct FunctionSignature {
    pub inputs: Vec<FnParam>,
    pub output: Option<Lenient<Type>>,
    pub is_c_variadic: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct FnParam {
    pub name: String,
    pub ty: Lenient<Type>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct FunctionHeader {
    pub is_const: bool,
    pub is_unsafe: bool,
    pub is_async: bool,
    pub abi: Lenient<Abi>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub(crate) struct AbiUnwind {
    pub unwind: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) enum Abi {
    Rust,
    C(AbiUnwind),
    Cdecl(AbiUnwind),
    Stdcall(AbiUnwind),
    Fastcall(AbiUnwind),
    Aapcs(AbiUnwind),
    Win64(AbiUnwind),
    SysV64(AbiUnwind),
    System(AbiUnwind),
    Other(String),
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Trait {
    pub is_auto: bool,
    pub is_unsafe: bool,
    pub items: Vec<ItemId>,
    pub generics: Generics,
    pub bounds: Vec<Lenient<GenericBound>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TraitAlias {
    pub generics: Generics,
    pub params: Vec<Lenient<GenericBound>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Impl {
    pub is_unsafe: bool,
    pub generics: Generics,
    #[serde(rename = "trait")]
    pub trait_path: Option<Path>,
    #[serde(rename = "for")]
    pub for_type: Lenient<Type>,
    pub items: Vec<ItemId>,
    pub is_negative: bool,
    pub is_synthetic: bool,
    pub blanket_impl: Option<Lenient<Type>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TypeAlias {
    #[serde(rename = "type")]
    pub ty: Lenient<Type>,
    pub generics: Generics,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Constant {
    pub expr: String,
    pub value: Option<String>,
}

impl Constant {
    pub(crate) fn display(&self) -> &str {
        self.value
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.expr)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ConstantItem {
    #[serde(rename = "type")]
    pub ty: Lenient<Type>,
    #[serde(rename = "const")]
    pub const_val: Constant,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Static {
    #[serde(rename = "type")]
    pub ty: Lenient<Type>,
    pub is_mutable: bool,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MacroKind {
    Bang,
    Attr,
    Derive,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ProcMacro {
    pub kind: Lenient<MacroKind>,
    pub helpers: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct AssocConst {
    #[serde(rename = "type")]
    pub ty: Lenient<Type>,
    pub value: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct AssocType {
    pub generics: Generics,
    pub bounds: Vec<Lenient<GenericBound>>,
    #[serde(rename = "type")]
    pub ty: Option<Lenient<Type>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ExternCrate {
    pub name: String,
    pub rename: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Primitive {
    pub name: String,
    pub impls: Vec<ItemId>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Generics {
    pub params: Vec<GenericParam>,
    pub where_predicates: Vec<Lenient<WherePredicate>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct GenericParam {
    pub name: String,
    pub kind: Lenient<GenericParamKind>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GenericParamKind {
    Lifetime {
        #[serde(default)]
        outlives: Vec<String>,
    },
    Type {
        #[serde(default)]
        bounds: Vec<Lenient<GenericBound>>,
        default: Option<Lenient<Type>>,
        #[serde(default)]
        is_synthetic: bool,
    },
    Const {
        #[serde(rename = "type")]
        ty: Lenient<Type>,
        default: Option<String>,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) enum WherePredicate {
    #[serde(rename = "bound_predicate")]
    Bound {
        #[serde(rename = "type")]
        ty: Lenient<Type>,
        #[serde(default)]
        bounds: Vec<Lenient<GenericBound>>,
        #[serde(default)]
        generic_params: Vec<GenericParam>,
    },
    #[serde(rename = "lifetime_predicate")]
    Lifetime {
        lifetime: String,
        #[serde(default)]
        outlives: Vec<String>,
    },
    #[serde(rename = "eq_predicate")]
    Eq {
        lhs: Lenient<Type>,
        rhs: Lenient<Term>,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GenericBound {
    TraitBound {
        #[serde(rename = "trait")]
        trait_path: Path,
        #[serde(default)]
        generic_params: Vec<GenericParam>,
        #[serde(default)]
        modifier: Lenient<TraitBoundModifier>,
    },
    Outlives(String),
    Use(Vec<Lenient<PreciseCapturingArg>>),
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TraitBoundModifier {
    None,
    Maybe,
    MaybeConst,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PreciseCapturingArg {
    Lifetime(String),
    Param(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Term {
    Type(Lenient<Type>),
    Constant(Constant),
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Path {
    pub path: String,
    pub args: Option<Box<Lenient<GenericArgs>>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GenericArgs {
    AngleBracketed {
        #[serde(default)]
        args: Vec<Lenient<GenericArg>>,
        #[serde(default)]
        constraints: Vec<AssocItemConstraint>,
    },
    Parenthesized {
        #[serde(default)]
        inputs: Vec<Lenient<Type>>,
        output: Option<Lenient<Type>>,
    },
    ReturnTypeNotation,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GenericArg {
    Lifetime(String),
    Type(Lenient<Type>),
    Const(Constant),
    Infer,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct AssocItemConstraint {
    pub name: String,
    pub args: Option<Box<Lenient<GenericArgs>>>,
    pub binding: Lenient<AssocItemConstraintKind>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AssocItemConstraintKind {
    Equality(Lenient<Term>),
    Constraint(Vec<Lenient<GenericBound>>),
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct DynTrait {
    pub traits: Vec<PolyTrait>,
    pub lifetime: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PolyTrait {
    #[serde(rename = "trait")]
    pub trait_path: Path,
    pub generic_params: Vec<GenericParam>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct FunctionPointer {
    pub sig: FunctionSignature,
    pub generic_params: Vec<GenericParam>,
    pub header: FunctionHeader,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Type {
    ResolvedPath(Path),
    DynTrait(DynTrait),
    Generic(String),
    Primitive(String),
    FunctionPointer(Box<FunctionPointer>),
    Tuple(Vec<Lenient<Type>>),
    Slice(Box<Lenient<Type>>),
    Array {
        #[serde(rename = "type")]
        elem: Box<Lenient<Type>>,
        len: String,
    },
    Pat {
        #[serde(rename = "type")]
        base: Box<Lenient<Type>>,
        #[serde(rename = "__pat_unstable_do_not_use", default)]
        pat: String,
    },
    ImplTrait(Vec<Lenient<GenericBound>>),
    Infer,
    RawPointer {
        is_mutable: bool,
        #[serde(rename = "type")]
        ty: Box<Lenient<Type>>,
    },
    BorrowedRef {
        lifetime: Option<String>,
        #[serde(default)]
        is_mutable: bool,
        #[serde(rename = "type")]
        ty: Box<Lenient<Type>>,
    },
    QualifiedPath {
        name: String,
        args: Option<Box<Lenient<GenericArgs>>>,
        self_type: Box<Lenient<Type>>,
        #[serde(rename = "trait")]
        trait_path: Option<Path>,
    },
}

/// Decompresses zstd bytes if compressed, or borrows raw JSON bytes unchanged.
///
/// # Errors
///
/// Returns [`RustdocError::DecompressInit`] or [`RustdocError::DecompressRead`]
/// if zstd decoding fails, or [`RustdocError::TooLarge`] if the decoded payload
/// exceeds 512 MiB.
pub fn decode_bytes(raw: &[u8]) -> Result<Cow<'_, [u8]>, RustdocError> {
    if !raw.starts_with(&ZSTD_MAGIC) {
        if raw.len() as u64 > MAX_JSON_BYTES {
            return Err(RustdocError::TooLarge {
                limit_bytes: MAX_JSON_BYTES,
            });
        }
        return Ok(Cow::Borrowed(raw));
    }
    let decoder = StreamingDecoder::new(raw)?;
    let mut limited = decoder.take(MAX_JSON_BYTES + 1);
    let mut out = Vec::new();
    limited.read_to_end(&mut out)?;
    if out.len() as u64 > MAX_JSON_BYTES {
        return Err(RustdocError::TooLarge {
            limit_bytes: MAX_JSON_BYTES,
        });
    }
    Ok(Cow::Owned(out))
}

/// Parses rustdoc JSON from either plain JSON or zstd-compressed bytes.
///
/// # Errors
///
/// Returns [`RustdocError`] if decompression or JSON deserialization fails.
pub fn parse_bytes(raw: &[u8]) -> Result<Crate, RustdocError> {
    let json = decode_bytes(raw)?;
    Ok(serde_json::from_slice(&json)?)
}

impl<'de> Deserialize<'de> for FnParam {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FnParamVisitor;
        impl<'de> Visitor<'de> for FnParamVisitor {
            type Value = FnParam;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a 2-element array [param_name, param_type]")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let name: String = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let ty: Lenient<Type> = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(FnParam { name, ty })
            }
        }
        deserializer.deserialize_seq(FnParamVisitor)
    }
}

impl<'de> Deserialize<'de> for ItemKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ItemKindVisitor;
        impl<'de> Visitor<'de> for ItemKindVisitor {
            type Value = ItemKind;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an externally-tagged rustdoc ItemEnum")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(match v {
                    "extern_type" => ItemKind::ExternType,
                    other => ItemKind::Unknown {
                        tag: other.to_owned(),
                    },
                })
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let Some(key) = map.next_key::<String>()? else {
                    return Ok(ItemKind::Unknown { tag: String::new() });
                };
                let value = match key.as_str() {
                    "module" => ItemKind::Module(map.next_value()?),
                    "use" => ItemKind::Use(map.next_value()?),
                    "struct" => ItemKind::Struct(map.next_value()?),
                    "struct_field" => ItemKind::StructField(map.next_value()?),
                    "enum" => ItemKind::Enum(map.next_value()?),
                    "variant" => ItemKind::Variant(map.next_value()?),
                    "union" => ItemKind::Union(map.next_value()?),
                    "function" => ItemKind::Function(map.next_value()?),
                    "trait" => ItemKind::Trait(map.next_value()?),
                    "trait_alias" => ItemKind::TraitAlias(map.next_value()?),
                    "impl" => ItemKind::Impl(map.next_value()?),
                    "type_alias" => ItemKind::TypeAlias(map.next_value()?),
                    "constant" => ItemKind::Constant(map.next_value()?),
                    "static" => ItemKind::Static(map.next_value()?),
                    "macro" => ItemKind::Macro(map.next_value()?),
                    "proc_macro" => ItemKind::ProcMacro(map.next_value()?),
                    "assoc_const" => ItemKind::AssocConst(map.next_value()?),
                    "assoc_type" => ItemKind::AssocType(map.next_value()?),
                    "extern_crate" => ItemKind::ExternCrate(map.next_value()?),
                    "primitive" => ItemKind::Primitive(map.next_value()?),
                    _ => {
                        let _: IgnoredAny = map.next_value()?;
                        ItemKind::Unknown { tag: key }
                    }
                };
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(value)
            }
        }
        deserializer.deserialize_any(ItemKindVisitor)
    }
}
