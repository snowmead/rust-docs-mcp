# Changelog

## 1.0.1

Three fixes.

- `get_item` by path returns every item at that path in the crate's own docs,
  for example the module and the re-export for `tracing::instrument`, and the
  module, the re-exported function and the macro for `sqlx::query`. An item
  that lives in another crate still shows as its `pub use` line (#80).
- A crate name works with `-` or `_`: `futures_util` finds `futures-util`, and
  `serde-json` finds `serde_json`. A lookup tries the name as given, then all
  `-`, then all `_`. Both spellings share one cache entry (#79).
- A cached path crate answers only to its package name, its lib name or its
  `crate` override. Before, a read with a sibling workspace member's name
  showed one member's structure with the other's features. Entries that 1.0.0
  mixed are repaired on the next read (#81).

Library: `DocsCache::resolve_version` and `DocsRsClient::resolve_version` are
now `resolve_crate`.

## 1.0.0

A rewrite. Agents get the same Rust docs through 6 tools instead of 15, read
from docs.rs instead of a local build of every crate. Nightly Rust is optional.
The release notes on GitHub list the breaking changes and the 0.x-to-1.0 tool
table: https://github.com/snowmead/rust-docs-mcp/releases/tag/v1.0.0
