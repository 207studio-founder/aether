# Contributing to Aether

Thank you for helping make **Aether** faster, safer, and easier to run everywhere.

## Development Prerequisites

- Rust (`rustc` + `cargo`, stable 2021 edition)
- Python 3 (for running the Polyglot benchmark harness)
- Optional: Go / Node.js if running multi-language Polyglot exercises

## Local Workflow

```sh
# 1. Run all workspace unit & integration tests
cargo test --workspace

# 2. Enforce zero clippy warnings across all targets
cargo clippy --workspace --all-targets -- -D warnings

# 3. Verify zero-comment style rule across crates/
(grep -rnE '//|/\*' crates/ | grep -vE '(https?://|blob://|127\.0\.0\.1|/\*|\\\*|\.\*)' && exit 1 || echo "OK")

# 4. Build optimized release binary & run host microbenchmarks
cargo build --release --target-dir target
./target/release/aether bench
./target/release/aether doctor
```

## Engineering Rules

1. **Zero inline prose comments in source files**: Keep names, types, small helper functions, and tests self-documenting (keep only directives whose removal fails a check and required legal notices). Put unencoded rationale or external constraints in the commit body (`Why: path::symbol — reason`).
2. **Atomic persistence**: Persistent state writes must use temp-file + `sync_all` + `rename` with owner-only permissions (`0o600` for vault secrets).
3. **Commercial AuthBoundary discipline**: Never read or import private credentials from first-party CLIs (`~/.codex/auth.json`, Keychain entries, etc.). Use documented OAuth PKCE / Device flows, user-provided API keys, or explicit subprocess wrappers.
4. **Tests required**: Include regression tests for every bug fix, parser change, and auth/wire/sandbox edge case.

## Pull Requests

- Target the `main` branch with a focused, minimal diff.
- Include the exact command outputs you ran (`cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`).
