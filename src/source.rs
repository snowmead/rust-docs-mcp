//! Safe source-file lookup and context-line snippet extraction for rustdoc spans.

use crate::domain::{CrateName, CrateVersion};
use crate::rustdoc::Span;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

/// Default number of extra context lines shown before and after an item span.
pub const DEFAULT_CONTEXT_LINES: usize = 3;

const MAX_SOURCE_FILE_BYTES: u64 = 16 * 1024 * 1024;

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
    /// Source files are unavailable, exceed the size cap, or span lines are out of range.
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

/// Returns `$CARGO_HOME` if set, otherwise `<home>/.cargo`.
pub fn default_cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| etcetera::home_dir().ok().map(|h| h.join(".cargo")))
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
    let dir = format!("{crate_name}-{version}");
    fs::read_dir(cargo_home?.join("registry").join("src"))
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().ok().is_some_and(|ft| ft.is_dir()))
        .map(|e| e.path().join(&dir))
        .find(|cand| cand.join("Cargo.toml").is_file())
}

/// Reads an optional [`Span`] from `source_root` into a Markdown `## Source` section.
///
/// # Errors
///
/// Returns [`SourceReadError`] if the span or source root is missing, the path
/// escapes `source_root`, the file exceeds the size cap, or I/O fails.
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
    let root = source_root.ok_or_else(|| {
        unavail(format!(
            "source files for `{crate_name}` {version} are not cached or in Cargo's registry"
        ))
    })?;
    let io = |p: &Path| {
        let path = p.to_path_buf();
        move |source| SourceReadError::Io { path, source }
    };
    let canon_root = fs::canonicalize(root).map_err(io(root))?;
    let joined = canon_root.join(rel);
    let canon_file = fs::canonicalize(&joined).map_err(io(&joined))?;
    if !canon_file.starts_with(&canon_root) {
        return Err(SourceReadError::UnsafeSpanPath {
            filename: span.filename.clone(),
        });
    }
    if fs::metadata(&canon_file).map_err(io(&canon_file))?.len() > MAX_SOURCE_FILE_BYTES {
        return Err(unavail(format!(
            "source file `{}` exceeded {MAX_SOURCE_FILE_BYTES} bytes",
            span.filename
        )));
    }
    let content = fs::read_to_string(&canon_file).map_err(io(&canon_file))?;
    let lines: Vec<&str> = content.lines().collect();
    let start = span.start_line().max(1);
    let end = span.end_line().max(start);
    if start > lines.len() {
        return Err(unavail(format!(
            "span line {start} exceeds `{}` length ({} lines)",
            span.filename,
            lines.len()
        )));
    }
    let ws = start.saturating_sub(context_lines).max(1);
    let we = end.saturating_add(context_lines).min(lines.len());
    let w = we.to_string().len();
    let mut out = format!("## Source (`{}:{start}-{end}`)\n\n```rust\n", span.filename);
    for (i, line) in lines[(ws - 1)..we].iter().enumerate() {
        let _ = writeln!(out, "{:>w$} | {line}", ws + i);
    }
    out.push_str("```");
    Ok(out)
}

fn unavail(reason: String) -> SourceReadError {
    SourceReadError::Unavailable { reason }
}

fn is_safe_relative(path: &Path) -> bool {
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
