fmt:
    cargo fmt

# The same checks as CI.
check:
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test
    cargo deny check
