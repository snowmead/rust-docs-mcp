# Changelog

## 1.3.0

`latest` and version ranges now check crates.io at most once a day (#77).

- A read with `version` omitted, `"latest"` or a range asks the crates.io
  index at most once a day per crate, and moves to a newer release when
  docs.rs serves its docs. Before, it stayed on the first cached version until
  `cache_crate` with `force: true`.
- Offline, or when docs.rs has no docs for the new release, it answers from the
  cache as before. A stalled network costs one 3-second wait, then 5 minutes
  of answers from the cache.
- Exact versions, git and local sources, and `force: true` work as before.
- Each crate cached before 1.3.0 asks crates.io once on its first read.

## 1.2.2

Published on crates.io: `cargo install --locked rust-docs-mcp`. Each final
release tag now publishes the crate (#97). The code is the same as 1.2.1.

## 1.2.1

Better "did you mean" (#91).

- A typo now gets a suggestion through a re-export (`clap::Comand` suggests
  `clap::Command`), in a middle segment (`tokio::snyc::Mutex` suggests
  `tokio::sync::Mutex`) and among associated items
  (`tokio::sync::Mutex::lok` suggests `lock`).
- A miss in a large module is faster: about 0.8 ms in `libc`'s root module,
  against 3.7 ms in 1.2.0. No suggestion that 1.2.0 made is lost.

## 1.2.0

Small fixes from the 1.0 smoke test (#82). One of them changes what the tools
accept, so this is a minor release.

- A tool call with an unknown parameter is now an error that names it and the
  tool's valid parameters (a nested one as `source.<field>`). Before, it was
  ignored: a misspelled `ver` in `remove_crate` removed every version, and a
  misspelled `force` skipped the refresh. The input schemas now say
  `additionalProperties: false`.
- A missing item suggests up to three near names from the same module
  (`serde_json::from_string` suggests `from_str`).
- A yanked version and a version that never existed get different messages.
- The docs.rs hint shows the nested `source` form for `cache_crate`.
- `cache_status` labels every crates.io entry `[docs.rs]`.

Library: `SourceError` has a new variant, `VersionYanked`.

## 1.1.0

`get_item` follows a re-export into the crate that defines the item (#78).

- `clap::Command`, `futures::StreamExt`, `reqwest::header::HeaderMap` and
  `tokio::main` now answer with the item itself. The title is the path you
  asked for; the line under it names the defining crate and its version.
- It works for crates.io crates, up to 3 crates deep. The dependency is the
  newest version that the crate's requirements allow, unless a matching
  version is already in the cache.
- What a hop needs is stored in the cache, so a lookup that resolved once
  resolves again offline. A hop that fails falls back to the 1.0 answer.
- Not followed: path and git sources, `search_items`, `crate_overview`, and
  re-exports that a crate hides from its docs (`bevy::prelude`).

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
