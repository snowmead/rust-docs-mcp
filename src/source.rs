//! Safe source-file lookup and context-line snippet extraction for rustdoc spans.

use crate::cache::{CacheSlot, DocsCache};
use crate::domain::{CrateName, CrateVersion};
use crate::rustdoc::Span;
use crate::sources;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

/// Default number of extra context lines shown before and after an item span.
pub const DEFAULT_CONTEXT_LINES: usize = 3;
/// Maximum number of extra context lines allowed per snippet request.
pub const MAX_CONTEXT_LINES: usize = 50;
/// Maximum readable source file size (4 MiB), shared across tool snippets and `rustdoc://` resources.
pub const MAX_SOURCE_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Errors produced when locating or reading item source code.
#[derive(Debug, Error)]
pub enum SourceReadError {
    /// Rustdoc JSON did not record a source span for this item.
    #[error("no source span recorded for this item")]
    MissingSpan,
    /// Span filename is empty, absolute (such as `/rustc/...`), or escapes the crate root.
    #[error("source path `{filename}` is outside the crate root")]
    UnsafeSpanPath {
        /// Rejected span filename.
        filename: String,
    },
    /// Source file exceeded [`MAX_SOURCE_FILE_BYTES`].
    #[error("source file `{filename}` exceeds {limit_bytes} byte limit")]
    FileTooLarge {
        /// Oversized filename.
        filename: String,
        /// Configured byte limit.
        limit_bytes: u64,
    },
    /// Source files are unavailable or span lines are out of range.
    #[error("{reason}")]
    Unavailable {
        /// Reason source could not be extracted.
        reason: String,
    },
    /// Filesystem I/O failure.
    #[error("failed to read source file `{path}`: {source}")]
    Io {
        /// Filesystem path involved.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
}

/// Returns candidate source roots for `crate_name` `version`: cached `source/` first,
/// followed by crates.io registry directories under `$CARGO_HOME`.
pub fn candidate_source_roots(
    cache_root: &Path,
    crate_name: &CrateName,
    version: &CrateVersion,
) -> Vec<PathBuf> {
    let mut roots = vec![
        cache_root
            .join("crates")
            .join(crate_name.as_str())
            .join(version.to_string())
            .join("source"),
    ];
    roots.extend(sources::cargo_registry_source_dirs(crate_name, version));
    roots
}

/// Returns candidate source roots for any cached [`CacheSlot`]: registry slots check
/// cached `source/` then `$CARGO_HOME`; Git slots check their cached `source/`; Path
/// slots check their recorded local `source_path` and optional cached `source/`.
pub(crate) fn slot_source_roots(cache: &DocsCache, slot: &CacheSlot) -> Vec<PathBuf> {
    match slot {
        CacheSlot::Registry { name, version } => {
            candidate_source_roots(cache.root(), name, version)
        }
        CacheSlot::Git {
            url_hash: _,
            commit: _,
        } => vec![cache.slot_dir(slot).join("source")],
        CacheSlot::Path { path_hash: _ } => {
            let slot_dir = cache.slot_dir(slot);
            let mut roots = Vec::new();
            if let Some(src) =
                sources::read_json::<sources::CrateMetadata>(&slot_dir.join("source.json"))
                    .and_then(|m| m.source_path)
            {
                roots.push(src);
            }
            let cached_src = slot_dir.join("source");
            if cached_src.is_dir() {
                roots.push(cached_src);
            }
            roots
        }
    }
}

/// Locates the crate's source root: cached `source/` first, then Cargo's registry in place.
pub fn find_source_root(
    cached_source_dir: &Path,
    cargo_home: Option<&Path>,
    crate_name: &CrateName,
    version: &CrateVersion,
) -> Option<PathBuf> {
    if cached_source_dir.is_dir() {
        return Some(cached_source_dir.to_path_buf());
    }
    match cargo_home {
        Some(home) => sources::find_cargo_registry_source_in(home, crate_name, version),
        None => sources::find_cargo_registry_source(crate_name, version),
    }
}

/// Reads a relative source file from the first matching root in `roots`, enforcing
/// safe relative paths, canonical containment, regular-file checks, and [`MAX_SOURCE_FILE_BYTES`].
///
/// # Errors
///
/// Returns [`SourceReadError`] if `rel_file` escapes a root, exceeds [`MAX_SOURCE_FILE_BYTES`],
/// cannot be found in any root, or fails to read.
pub fn read_source_file(
    roots: &[PathBuf],
    rel_file: &Path,
    crate_name: &CrateName,
    version: &CrateVersion,
) -> Result<String, SourceReadError> {
    let display = rel_file.to_string_lossy().into_owned();
    if !is_safe_relative(rel_file) {
        return Err(SourceReadError::UnsafeSpanPath { filename: display });
    }
    for root in roots {
        let Ok(canon_root) = fs::canonicalize(root) else {
            continue;
        };
        let joined = canon_root.join(rel_file);
        let canon_file = match fs::canonicalize(&joined) {
            Ok(p) => p,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(SourceReadError::Io {
                    path: joined,
                    source,
                });
            }
        };
        if !canon_file.starts_with(&canon_root) {
            return Err(SourceReadError::UnsafeSpanPath { filename: display });
        }
        let meta = fs::metadata(&canon_file).map_err(|source| SourceReadError::Io {
            path: canon_file.clone(),
            source,
        })?;
        if !meta.is_file() {
            continue;
        }
        if meta.len() > MAX_SOURCE_FILE_BYTES {
            return Err(SourceReadError::FileTooLarge {
                filename: display,
                limit_bytes: MAX_SOURCE_FILE_BYTES,
            });
        }
        return fs::read_to_string(&canon_file).map_err(|source| SourceReadError::Io {
            path: canon_file,
            source,
        });
    }
    Err(SourceReadError::Unavailable {
        reason: format!("source `{display}` not found for `{crate_name}` {version}"),
    })
}

/// Per-batch source reader that loads each referenced file from disk at most once.
pub struct SourceReader {
    roots: Vec<PathBuf>,
    crate_name: CrateName,
    version: CrateVersion,
    files: HashMap<String, Result<String, CachedReadErr>>,
    disk_reads: usize,
}

impl SourceReader {
    /// Creates a batch reader searching `roots` in order.
    pub fn new(roots: Vec<PathBuf>, crate_name: CrateName, version: CrateVersion) -> Self {
        Self {
            roots,
            crate_name,
            version,
            files: HashMap::new(),
            disk_reads: 0,
        }
    }

    /// Returns how many distinct files this reader loaded from disk.
    pub fn disk_reads(&self) -> usize {
        self.disk_reads
    }

    /// Reads an optional [`Span`] into a Markdown `## Source` section, reusing cached file contents.
    ///
    /// # Errors
    ///
    /// Returns [`SourceReadError`] if the span is missing, invalid, unreadable, or out of range.
    pub fn read_span(
        &mut self,
        span: Option<&Span>,
        context_lines: usize,
    ) -> Result<String, SourceReadError> {
        let span = span.ok_or(SourceReadError::MissingSpan)?;
        let context_lines = context_lines.min(MAX_CONTEXT_LINES);
        if !self.files.contains_key(&span.filename) {
            let loaded = read_source_file(
                &self.roots,
                Path::new(&span.filename),
                &self.crate_name,
                &self.version,
            );
            let cached = match loaded {
                Ok(text) => {
                    self.disk_reads += 1;
                    Ok(text)
                }
                Err(err) => Err(CachedReadErr::from_error(err)),
            };
            self.files.insert(span.filename.clone(), cached);
        }
        let content = match self.files.get(&span.filename) {
            Some(Ok(text)) => text.as_str(),
            Some(Err(err)) => return Err(err.to_error()),
            None => unreachable!("file entry was just inserted"),
        };
        format_span_snippet(&span.filename, content, span, context_lines)
    }
}

/// Reads an optional [`Span`] from `source_root` into a Markdown `## Source` section.
///
/// # Errors
///
/// Returns [`SourceReadError`] if the span or source root is missing, the path
/// escapes `source_root`, the file exceeds [`MAX_SOURCE_FILE_BYTES`], or I/O fails.
pub fn read_item_source(
    source_root: Option<&Path>,
    span: Option<&Span>,
    crate_name: &CrateName,
    version: &CrateVersion,
    context_lines: usize,
) -> Result<String, SourceReadError> {
    let span = span.ok_or(SourceReadError::MissingSpan)?;
    let rel = Path::new(&span.filename);
    if !is_safe_relative(rel) {
        return Err(SourceReadError::UnsafeSpanPath {
            filename: span.filename.clone(),
        });
    }
    let root = source_root.ok_or_else(|| SourceReadError::Unavailable {
        reason: format!(
            "source files for `{crate_name}` {version} are not cached or in Cargo's registry"
        ),
    })?;
    let content = read_source_file(&[root.to_path_buf()], rel, crate_name, version)?;
    format_span_snippet(
        &span.filename,
        &content,
        span,
        context_lines.min(MAX_CONTEXT_LINES),
    )
}

enum CachedReadErr {
    UnsafeSpanPath { filename: String },
    FileTooLarge { filename: String, limit_bytes: u64 },
    Unavailable { reason: String },
}

impl CachedReadErr {
    fn from_error(err: SourceReadError) -> Self {
        match err {
            SourceReadError::UnsafeSpanPath { filename } => Self::UnsafeSpanPath { filename },
            SourceReadError::FileTooLarge {
                filename,
                limit_bytes,
            } => Self::FileTooLarge {
                filename,
                limit_bytes,
            },
            SourceReadError::Unavailable { reason } => Self::Unavailable { reason },
            other => Self::Unavailable {
                reason: other.to_string(),
            },
        }
    }

    fn to_error(&self) -> SourceReadError {
        match self {
            Self::UnsafeSpanPath { filename } => SourceReadError::UnsafeSpanPath {
                filename: filename.clone(),
            },
            Self::FileTooLarge {
                filename,
                limit_bytes,
            } => SourceReadError::FileTooLarge {
                filename: filename.clone(),
                limit_bytes: *limit_bytes,
            },
            Self::Unavailable { reason } => SourceReadError::Unavailable {
                reason: reason.clone(),
            },
        }
    }
}

fn format_span_snippet(
    filename: &str,
    content: &str,
    span: &Span,
    context_lines: usize,
) -> Result<String, SourceReadError> {
    let lines: Vec<&str> = content.lines().collect();
    let start = span.start_line().max(1);
    let end = span.end_line().max(start);
    if start > lines.len() {
        return Err(SourceReadError::Unavailable {
            reason: format!(
                "span line {start} exceeds `{filename}` length ({} lines)",
                lines.len()
            ),
        });
    }
    let ws = start.saturating_sub(context_lines).max(1);
    let we = end.saturating_add(context_lines).min(lines.len());
    let w = we.to_string().len();
    let mut out = format!("## Source (`{filename}:{start}-{end}`)\n\n```rust\n");
    for (i, line) in lines[(ws - 1)..we].iter().enumerate() {
        let _ = writeln!(out, "{:>w$} | {line}", ws + i);
    }
    out.push_str("```");
    Ok(out)
}

fn is_safe_relative(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    if raw.is_empty() || raw.contains(['\0', '\\']) {
        return false;
    }
    let mut has_normal = false;
    path.components().all(|c| match c {
        Component::Normal(_) => {
            has_normal = true;
            true
        }
        Component::CurDir => true,
        Component::RootDir | Component::Prefix(_) | Component::ParentDir => false,
    }) && has_normal
}
