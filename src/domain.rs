//! Validated domain types for crate names, versions, and Rust item paths.

use semver::{Version, VersionReq};
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

/// Maximum crate name length allowed by crates.io.
const MAX_CRATE_NAME_LEN: usize = 64;

/// Errors produced when parsing or validating domain values.
#[derive(Debug, Error)]
pub enum DomainError {
    /// The crate name does not satisfy crates.io naming rules.
    #[error("invalid crate name `{input}`: {reason}")]
    InvalidCrateName {
        /// Original rejected input.
        input: String,
        /// Explanation of which naming rule failed.
        reason: &'static str,
    },
    /// The version specification is neither `latest`, an exact semver version, nor a valid requirement.
    #[error("invalid version specification `{input}`: {source}")]
    InvalidVersionSpec {
        /// Original rejected input.
        input: String,
        /// Underlying semver parse error.
        #[source]
        source: semver::Error,
    },
    /// The item path is empty or contains an empty segment.
    #[error("invalid item path `{input}`: {reason}")]
    InvalidItemPath {
        /// Original rejected input.
        input: String,
        /// Explanation of why the path was rejected.
        reason: &'static str,
    },
}

/// A validated crates.io crate name.
///
/// Guarantees a non-empty ASCII identifier-like name with no path separators,
/// so it is safe to embed in URLs and cache paths.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CrateName {
    value: String,
}

impl CrateName {
    /// Returns the crate name as a string slice.
    pub fn as_str(&self) -> &str {
        &self.value
    }

    /// Returns the Rust library identifier form (`-` replaced by `_`).
    pub fn lib_ident(&self) -> String {
        self.value.replace('-', "_")
    }

    /// Returns a lowercase key with `_` normalized to `-`, matching crates.io name equivalence.
    pub(crate) fn normalized_key(&self) -> String {
        self.value.to_ascii_lowercase().replace('_', "-")
    }

    /// Returns `true` if `self` and `other` name the same crates.io package
    /// (ASCII case-insensitive, treating `-` and `_` as equivalent).
    pub(crate) fn same_package(&self, other: &Self) -> bool {
        self.normalized_key() == other.normalized_key()
    }

    /// Returns distinct (case-insensitive) sparse-index spellings: `self`, all `-`, all `_`.
    pub(crate) fn index_spelling_candidates(&self) -> Vec<Self> {
        let mut out = vec![self.clone()];
        let lower = self.value.to_ascii_lowercase();
        for value in [lower.replace('_', "-"), lower.replace('-', "_")] {
            if !out.iter().any(|e| e.value.eq_ignore_ascii_case(&value)) {
                out.push(Self { value });
            }
        }
        out
    }

    /// Returns the lowercase crates.io sparse index relative path for this crate.
    pub fn sparse_index_path(&self) -> String {
        let lower = self.value.to_ascii_lowercase();
        match lower.len() {
            1 => format!("1/{lower}"),
            2 => format!("2/{lower}"),
            3 => format!("3/{}/{lower}", &lower[..1]),
            _ => format!("{}/{}/{lower}", &lower[..2], &lower[2..4]),
        }
    }
}

impl FromStr for CrateName {
    type Err = DomainError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let err = |reason| DomainError::InvalidCrateName {
            input: raw.to_owned(),
            reason,
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(err("must not be empty"));
        }
        if trimmed.len() > MAX_CRATE_NAME_LEN {
            return Err(err("must be at most 64 characters"));
        }
        let mut chars = trimmed.chars();
        if !chars.next().is_some_and(|ch| ch.is_ascii_alphabetic()) {
            return Err(err("must start with an ASCII letter"));
        }
        if !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
            return Err(err("may contain only ASCII letters, digits, `-`, or `_`"));
        }
        Ok(Self {
            value: trimmed.to_owned(),
        })
    }
}

impl fmt::Display for CrateName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.value)
    }
}

/// A caller-supplied version selector before resolution against crates.io.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum VersionSpec {
    /// Resolve to the highest non-yanked release.
    Latest,
    /// Use an exact semantic version.
    Exact(Version),
    /// Resolve to the highest non-yanked release matching a semver requirement.
    Req(VersionReq),
}

impl VersionSpec {
    /// Picks the highest version from `versions` matching this specification.
    pub(crate) fn select(&self, versions: &[Version]) -> Option<CrateVersion> {
        let picked = match self {
            Self::Exact(exact) => versions.iter().find(|v| *v == exact),
            Self::Latest => versions
                .iter()
                .filter(|v| v.pre.is_empty())
                .max()
                .or_else(|| versions.iter().max()),
            Self::Req(req) => versions.iter().filter(|v| req.matches(v)).max(),
        };
        picked.cloned().map(CrateVersion::new)
    }
}

impl FromStr for VersionSpec {
    type Err = DomainError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("latest") {
            return Ok(Self::Latest);
        }
        if let Ok(exact) = Version::parse(trimmed) {
            return Ok(Self::Exact(exact));
        }
        match VersionReq::parse(trimmed) {
            Ok(req) => Ok(Self::Req(req)),
            Err(source) => Err(DomainError::InvalidVersionSpec {
                input: raw.to_owned(),
                source,
            }),
        }
    }
}

impl fmt::Display for VersionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Latest => f.write_str("latest"),
            Self::Exact(version) => write!(f, "{version}"),
            Self::Req(req) => write!(f, "{req}"),
        }
    }
}

/// A resolved concrete crate version.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CrateVersion {
    value: Version,
}

impl CrateVersion {
    /// Wraps a resolved [`Version`].
    pub fn new(version: Version) -> Self {
        Self { value: version }
    }

    /// Returns the inner semver [`Version`].
    pub fn as_semver(&self) -> &Version {
        &self.value
    }
}

impl fmt::Display for CrateVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.value)
    }
}

/// A validated `::`-separated Rust item path (for example `serde::de::Deserialize`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ItemPath {
    segments: Vec<String>,
}

impl ItemPath {
    /// Returns the non-empty path segments.
    pub fn segments(&self) -> &[String] {
        &self.segments
    }
}

impl FromStr for ItemPath {
    type Err = DomainError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let trimmed = input.trim();
        let stripped = trimmed.strip_prefix("::").unwrap_or(trimmed);
        if stripped.is_empty() {
            return Err(DomainError::InvalidItemPath {
                input: input.to_owned(),
                reason: "must not be empty",
            });
        }
        let segments: Vec<String> = stripped.split("::").map(str::to_owned).collect();
        if segments.iter().any(|seg| seg.is_empty()) {
            return Err(DomainError::InvalidItemPath {
                input: input.to_owned(),
                reason: "contains an empty path segment",
            });
        }
        Ok(Self { segments })
    }
}

impl fmt::Display for ItemPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.segments.join("::"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_name_validation_and_sparse_paths() {
        let one: CrateName = "a".parse().unwrap();
        assert_eq!(one.sparse_index_path(), "1/a");
        let two: CrateName = "ab".parse().unwrap();
        assert_eq!(two.sparse_index_path(), "2/ab");
        let three: CrateName = "abc".parse().unwrap();
        assert_eq!(three.sparse_index_path(), "3/a/abc");
        let long: CrateName = "Serde-Json".parse().unwrap();
        assert_eq!(long.sparse_index_path(), "se/rd/serde-json");
        assert_eq!(long.lib_ident(), "Serde_Json");

        for bad in ["", "1abc", "../etc", "a/b", "has space", "-dash"] {
            assert!(
                bad.parse::<CrateName>().is_err(),
                "expected error for `{bad}`"
            );
        }
    }

    #[test]
    fn version_spec_parsing() {
        assert_eq!(
            "latest".parse::<VersionSpec>().unwrap(),
            VersionSpec::Latest
        );
        assert_eq!("".parse::<VersionSpec>().unwrap(), VersionSpec::Latest);
        assert!(matches!(
            "1.0.219".parse::<VersionSpec>().unwrap(),
            VersionSpec::Exact(_)
        ));
        assert!(matches!(
            "^1.0".parse::<VersionSpec>().unwrap(),
            VersionSpec::Req(_)
        ));
        assert!(matches!(
            "1.0".parse::<VersionSpec>().unwrap(),
            VersionSpec::Req(_)
        ));
        assert!("not-a-version".parse::<VersionSpec>().is_err());
    }

    #[test]
    fn item_path_validation() {
        let p: ItemPath = "::serde::de::Deserialize".parse().unwrap();
        assert_eq!(p.to_string(), "serde::de::Deserialize");
        assert_eq!(p.segments(), ["serde", "de", "Deserialize"]);

        for bad in ["", "::", "serde::::Deserialize", "serde::"] {
            assert!(
                bad.parse::<ItemPath>().is_err(),
                "expected error for `{bad}`"
            );
        }
    }
}
