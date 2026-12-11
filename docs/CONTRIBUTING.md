# Contributing to rust-docs-mcp

## Setup

You need Rust 1.100 or newer. `rust-toolchain.toml` selects the stable
toolchain.

```sh
cargo build
cargo test
```

The default tests run offline against local mock servers. Four live tests are
ignored by default. They need network access to crates.io and docs.rs, and one
of them needs a nightly toolchain for a local docs build:

```sh
cargo test -- --ignored
```

## Checks

CI runs these checks on every pull request, and all of them must pass. `just
check` runs the first four.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo deny check
shellcheck install.sh
```

## Rules

- Open pull requests against `main`. Commit subjects and pull request titles
  use [Conventional Commits](https://www.conventionalcommits.org/).
- Keep the code and the dependency tree small. `scripts/budget` prints the
  non-test line count and the number of crates in `Cargo.lock`. `deny.toml`
  bans OpenSSL, native-tls, git2 and libz-sys.
- Add a test for each behavior you add or fix.
- The tools are declared in `src/surface.rs`. If you add, rename or remove a
  tool, also update the tool table in `README.md` and the allow-list entries
  in `install.sh`.

## Questions

Open an issue on GitHub.
