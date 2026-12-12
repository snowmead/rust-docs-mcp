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
        let norm = |b: u8| match b {
            b'_' => b'-',
            b => b.to_ascii_lowercase(),
        };
        self.value.len() == other.value.len()
            && self
                .value
                .bytes()
                .zip(other.value.bytes())
                .all(|(a, b)| norm(a) == norm(b))
    }

    /// Returns up to `max_candidates` distinct (case-insensitive) `-`/`_` spellings to probe
    /// in the crates.io sparse index, starting with `self`, then all-`-`, all-`_`, and mixed
    /// single-separator variants.
    ///
    /// For names with at most 3 separators and `max_candidates >= 8`, this covers every
    /// possible `-`/`_` combination.
    pub(crate) fn index_spelling_candidates(&self, max_candidates: usize) -> Vec<Self> {
        assert!(max_candidates > 0, "spelling candidate limit must be > 0");
        let lower = self.value.to_ascii_lowercase();
        let seps: Vec<usize> = lower
            .bytes()
            .enumerate()
            .filter_map(|(idx, b)| matches!(b, b'-' | b'_').then_some(idx))
            .collect();
        let mut out = Vec::with_capacity(max_candidates);
        out.push(self.clone());
        if !seps.is_empty() && out.len() < max_candidates {
            let all_dash = lower.replace('_', "-");
            let all_under = lower.replace('-', "_");
            let flips = [(&all_dash, '_'), (&all_under, '-')].into_iter().flat_map(
                |(base, replacement)| {
                    seps.iter().map(move |&pos| {
                        let mut value = String::with_capacity(base.len());
                        value.push_str(&base[..pos]);
                        value.push(replacement);
                        value.push_str(&base[pos + 1..]);
                        value
                    })
                },
            );
            for value in [all_dash.clone(), all_under.clone()]
                .into_iter()
                .chain(flips)
            {
                if out.len() == max_candidates {
                    break;
                }
                if !out
                    .iter()
                    .any(|existing| existing.value.eq_ignore_ascii_case(&value))
                {
                    out.push(Self { value });
                }
            }
        }
        assert!(out.len() <= max_candidates);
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
    fn crate_name_equivalence_and_spelling_candidates() {
        use std::collections::HashSet;

        let a: CrateName = "Futures_Util".parse().unwrap();
        let b: CrateName = "futures-util".parse().unwrap();
        let c: CrateName = "futures-core".parse().unwrap();
        assert!(a.same_package(&b));
        assert_eq!(a.normalized_key(), "futures-util");
        assert!(!a.same_package(&c));

        let plain: CrateName = "serde".parse().unwrap();
        assert_eq!(
            plain
                .index_spelling_candidates(8)
                .into_iter()
                .map(|n| n.as_str().to_owned())
                .collect::<Vec<_>>(),
            vec!["serde"]
        );

        // Mixed-case input deduplicates case-insensitively so it does not probe the same path twice.
        assert_eq!(
            a.index_spelling_candidates(8)
                .into_iter()
                .map(|n| n.as_str().to_owned())
                .collect::<Vec<_>>(),
            vec!["Futures_Util", "futures-util"]
        );

        let mixed_three: CrateName = "a-b_c-d".parse().unwrap();
        let cands: Vec<String> = mixed_three
            .index_spelling_candidates(8)
            .into_iter()
            .map(|n| n.as_str().to_owned())
            .collect();
        assert_eq!(cands.len(), 8);
        assert_eq!(&cands[..3], ["a-b_c-d", "a-b-c-d", "a_b_c_d"]);
        assert_eq!(
            cands
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect::<HashSet<_>>()
                .len(),
            8
        );
        assert!(cands.iter().any(|n| n == "a_b-c_d"));

        let five_seps: CrateName = "a_b_c_d_e_f".parse().unwrap();
        let five_cands: Vec<String> = five_seps
            .index_spelling_candidates(8)
            .into_iter()
            .map(|n| n.as_str().to_owned())
            .collect();
        assert_eq!(five_cands.len(), 8);
        assert_eq!(
            five_cands
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect::<HashSet<_>>()
                .len(),
            8
        );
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
