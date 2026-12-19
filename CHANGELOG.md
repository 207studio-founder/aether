# Changelog

All notable changes to **Aether** are documented in this file.

## [Unreleased]

### Added
- **Explicit background-reap notice (`aether-exec`)**: `exec` is foreground-only; background `&` jobs are reaped when the command returns, and the result now says so explicitly instead of dropping them silently.
- **Isolated read-only scratch dir (`aether-exec`)**: under macOS Seatbelt `ReadOnly`, commands get a private `0700` scratch directory exposed as `TMPDIR` and `TMPPREFIX`, plus a `mktemp` shim that resolves inside it, so temp-file tools keep working without widening write access (`/tmp` and `/var/tmp` stay denied; `WorkspaceWrite` keeps the shared `/tmp`). The scratch path is only allowed when it is a real canonical directory outside the workspace and vault, and the scratch root is pinned against removal, rename, chmod, and symlink swap. macOS `/bin/sh` heredocs ignore `TMPDIR` and fail there with a one-line hint; use `zsh -fc` or `mktemp`.
- **Live running-command progress & advisory `StaleRepeat` hint (`aether-cli` `wrap-claude`)**: commands still running after 30 s report live progress, and repeated identical calls get an advisory (non-blocking) `StaleRepeat` hint.
- **Accurate partial-message progress (`aether-cli`)**: turn and output token progress is accurate for partial messages.
- **Redacted one-line failure reasons (`aether-cli` `wrap-claude`)**: failed runs report a one-line reason with secrets redacted.
- **OS host hint (`aether-core`)**: the `exec` tool description names the host (`macOS (BSD)`, `Linux (GNU)`, or `Unix`) and states `foreground-only, `&` jobs die on return`. Tool-schema estimate stays `<= 81` tokens (`80` at this revision; system prompt untouched at `145`).
- **Full-access `/bin/ps` Seatbelt allowance (`aether-exec`)**: the macOS Seatbelt profile runs `/bin/ps` unsandboxed (`(with no-sandbox)`) under `FullAccess` only.
- **Stdin prompt support (`aether-cli`)**: prompts can be supplied on stdin instead of `argv`.

### Changed
- Turn-0 estimate at this revision is `225` tokens (`145` prompt + `80` one-tool schema) per `aether bench`; the `538`-token figure in README and ARCHITECTURE is the `0.1.0` 3-tool build.

## [0.1.0] - 2026-12-15

### Added
- **5-crate Rust workspace**: `aether-core`, `aether-auth`, `aether-wire`, `aether-exec`, `aether-cli` (~4.6 MB stripped LTO release binary, 2.15 ms p50 cold start, 3.42 MB idle Max RSS).
- **Multi-provider Auth Pool & Encrypted Vault (`aether-auth`)**:
  - AES-256-GCM vault (`0o600`, `O_EXCL` atomic writes, `Mutex` + `libc::flock`).
  - Official OpenAI `"Sign in with ChatGPT"` dynamic agent PKCE OAuth (`dynamic_agent_client` + RFC 8707 `resource`) and OpenRouter PKCE OAuth.
  - RFC 8628 Device Flow, `--key-stdin` API key onboarding, 429 multi-account failover, single-flight token refresh, and proactive `force_refresh` on HTTP 401.
- **Resilient 4-Protocol Wire Layer (`aether-wire`)**:
  - Normalized streaming SSE decoders for OpenAI Responses, OpenAI Chat Completions, Anthropic Messages (ephemeral cache breakpoints), and Google GenAI.
  - Sticky `prompt_cache_key` routing, `--reasoning-effort`, `--service-tier` (`priority`), exponential backoff on `408`/`429`/`5xx`, and turn-level `StreamClosed` recovery.
- **Hardened Parallel Execution & Smart Compaction (`aether-exec`)**:
  - Deny-first `PolicyGate` + macOS Seatbelt (`sandbox-exec`) with `TMPDIR` / `GOCACHE` / `GOPATH` isolation.
  - Hashline `patch` atomic read/replace/write + smart anti-ping-pong spill thresholds (16 KB / 320 lines shell, 12 KB / 300 lines unbounded file read) into BLAKE3 blobs.
  - 5-transport CLI driver registry (`DirectHttp`, `JsonRpc`, `StreamJson`, `Acp`, `Pty`) with explicit `AuthBoundary` separation.
- **UX, Diagnostics & Reproducible Benchmarks (`aether-cli`, `bench/`)**:
  - TTY-aware color UI (`NO_COLOR`-compliant), `aether setup`, `aether doctor`, and NDJSON-RPC 2.0 server (`aether serve`).
  - Dual independent pre-release security audits (`audits/astra-audit.md`, `audits/claude-audit.md`) with regression tests.
  - Reproducible 3-model × 12-task Aider Polyglot head-to-head benchmark suite + SVG chart renderer (`bench/render_charts.py`) + interactive GitHub Pages site (`docs/index.html`).
