# Changelog

All notable changes to **Aether** are documented in this file.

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
