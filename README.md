[![rust-docs banner](./assets/rust_docs_banner.jpeg)](https://github.com/snowmead/rust-docs-mcp)

[![Release](https://img.shields.io/github/v/release/snowmead/rust-docs-mcp)](https://github.com/snowmead/rust-docs-mcp/releases/latest)
[![Crates.io](https://img.shields.io/crates/v/rust-docs-mcp.svg)](https://crates.io/crates/rust-docs-mcp)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![CI](https://github.com/snowmead/rust-docs-mcp/actions/workflows/rust.yml/badge.svg?branch=main)](https://github.com/snowmead/rust-docs-mcp/actions/workflows/rust.yml)
[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/snowmead/rust-docs-mcp)

# rust-docs-mcp

rust-docs-mcp is an MCP (Model Context Protocol) server that gives AI agents
accurate documentation for any version of any Rust crate. It reads rustdoc
JSON, the machine-readable form of a crate's docs, from docs.rs or from a local
build. It answers with compact signatures, docs, methods, and source code.

## Install

### Prebuilt binary

```sh
curl -sSL https://raw.githubusercontent.com/snowmead/rust-docs-mcp/main/install.sh | bash
```

The installer:

- Downloads the binary for your platform from the latest GitHub release into
  `~/.local/bin`.
- Checks the binary against the release's `SHA256SUMS.txt`. If `gh` is
  installed and signed in, it also verifies the GitHub build attestation.
- Falls back to `cargo install --git` on platforms with no prebuilt binary,
  such as musl Linux.
- Renames old `mcp__rust-docs__*` entries in the `permissions.allow` list of
  `~/.claude/settings.json` to the 1.0 tool names, and saves a backup as
  `settings.json.bak`. This step needs `python3` or `jq`.
- Offers to register the server with Claude Code.

Prebuilt binaries exist for macOS (arm64, x86_64), Linux with glibc 2.35 or
newer (x86_64, arm64), and Windows x86_64 (run the installer from Git Bash or
MSYS2). Installer options: `--install-dir DIR`, `--version vX.Y.Z`,
`--claude-settings PATH`, and `--dry-run`. Pass them after `bash -s --`.

### Cargo

```sh
cargo install --locked rust-docs-mcp
```

This needs Rust 1.100 or newer. It does not change your Claude Code settings.

### Nix

```sh
nix profile install github:snowmead/rust-docs-mcp
```

## Connect an agent

**Claude Code.** If you answer `y`, the installer runs:

```sh
claude mcp add rust-docs -s user ~/.local/bin/rust-docs-mcp -t stdio
```

To skip permission prompts, add these entries to `permissions.allow`:
`mcp__rust-docs__get_item`, `mcp__rust-docs__search_items`,
`mcp__rust-docs__crate_overview`, `mcp__rust-docs__cache_status`, and
`mcp__rust-docs__cache_crate`.

**Other MCP clients.** The server speaks MCP over stdio and needs no arguments:

```json
{
  "mcpServers": {
    "rust-docs": {
      "command": "/home/you/.local/bin/rust-docs-mcp"
    }
  }
}
```

## Tools

The read tools take `crate` and an optional `version`: an exact version, a
semver requirement such as `^1.0`, or `latest` (the default). They fetch and
cache a crate the first time you ask for it.

| Tool | What it does |
|---|---|
| `get_item` | Returns the signature, docs, methods, and optional source of an item, by path (`serde::de::Deserialize`) or ID (`#75`). Takes up to 25 items per call. |
| `search_items` | Searches the items of a crate, fuzzy or exact, with kind and path filters. Omit `query` to browse. |
| `crate_overview` | Returns the module tree, Cargo features, and direct dependencies. Its `tree` section adds the full dependency tree when Cargo can resolve it offline. |
| `cache_crate` | Caches docs ahead of time from crates.io, a Git repository, or a local path, including workspace members. |
| `remove_crate` | Deletes one cached version of a crate, or all of them. |
| `cache_status` | Lists cached crates, versions, workspace members, and disk use. |

`get_item`, `search_items`, and `crate_overview` read cached Git and path
crates through their `source` and `member` parameters. Cached docs are also
MCP resources under `rustdoc://cache`,
`rustdoc://{crate}/{version}/item/{path}`, and
`rustdoc://{crate}/{version}/source/{file}`.

Some crates re-export their items from another crate: `clap::Command` comes
from `clap_builder`. For a crates.io crate, `get_item` follows the re-export,
up to 3 crates deep, and answers from the crate that defines the item, under
the path you asked for. `search_items` and `crate_overview` stay inside one
crate. A lookup that cannot follow a re-export names it.

## How it works

```text
get_item / search_items / crate_overview
        │
        ▼
  on-disk cache ──── hit ────▶ answer
        │ miss
        ▼
  docs.rs rustdoc JSON ── found ──▶ cache it, answer
        │ not on docs.rs
        ▼
  error ──▶ run cache_crate ──▶ local nightly `cargo rustdoc` ──▶ cache
```

- **Versions.** `latest` and semver requirements check the crates.io sparse
  index at most once a day per crate and move to a newer matching, non-yanked
  release when docs.rs serves it. Within the day, reads resolve from the stored
  index and use cached docs without hitting the network. If crates.io or
  docs.rs is unavailable, reads answer from the newest cached match and retry
  after five minutes. To check immediately (which also re-downloads the docs
  even when nothing is newer), call `cache_crate` with `force: true`.
- **docs.rs first.** docs.rs serves prebuilt rustdoc JSON for releases it
  built since 2025-05-23. A download needs no Rust toolchain.
- **Local build as the fallback.** `cache_crate` builds the docs with nightly
  `cargo rustdoc` when docs.rs has no JSON, and for Git and path sources. It
  tries all features, then the default features, then none. It uses any
  nightly installed through rustup, or the toolchain named in
  `RUST_DOCS_MCP_TOOLCHAIN`. A local build runs the crate's build scripts and
  proc macros, so build only code you trust. A build with chosen `features`
  is cached beside the default one; pass the same `features` options to the
  read tools to read it.
- **Sources.** `registry` is a crates.io crate. `git` is a shallow clone of a
  branch, tag, or commit; set `GITHUB_TOKEN` to read private GitHub
  repositories. `path` is a crate or workspace on disk.
- **Cache.** Docs stay on disk in the platform cache directory, for example
  `~/.cache/rust-docs-mcp/v1` on Linux and `~/Library/Caches/rust-docs-mcp/v1`
  on macOS. Change it with `--cache-dir` or `RUST_DOCS_MCP_CACHE_DIR`. The 8
  most recently used crates also stay parsed in memory.
- **Source code.** `get_item` reads source files from the cache or from
  Cargo's registry (`~/.cargo/registry/src`). When neither has a crates.io
  crate's source, it downloads the `.crate` archive, checks its checksum, and
  caches it.

## CLI

```sh
rust-docs-mcp            # run the MCP server over stdio (same as `serve`)
rust-docs-mcp call get_item --params '{"crate":"serde","path":"serde::Serialize"}'
rust-docs-mcp doctor     # check docs.rs, crates.io, the cache, git, nightly, GITHUB_TOKEN
rust-docs-mcp update     # replace this binary with the latest release
```

- `call` runs one tool, prints its text output, and exits. It exits with
  status 1 if the tool fails.
- `doctor` exits with status 1 if docs.rs or crates.io is unreachable, the
  cache is not writable, or GitHub rejects `GITHUB_TOKEN`. `--json` prints the
  report as JSON.
- `update` verifies the SHA-256 checksum and, if `gh` can check it, the GitHub
  attestation. Use `--version vX.Y.Z` to pick a release. `update` does not
  replace a symlink or a binary that Nix or Homebrew manages; upgrade those
  through the package manager.

## Upgrading from 0.x

1.0 replaces the 15 tools of 0.x with 6; the
[1.0.0 release notes](https://github.com/snowmead/rust-docs-mcp/releases/tag/v1.0.0)
map each old tool to its replacement and explain how to migrate.

## License

MIT. See [LICENSE](LICENSE).
