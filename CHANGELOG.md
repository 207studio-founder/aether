# Changelog

All notable changes to **Aether** are documented in this file.

## [Unreleased]

### Added
- **Swarm roll-up (`aether note merge`) and early blockers (`aether note block`)**: `note merge` reads worker ledgers without modifying them and writes a `SwarmReport` JSON with per-worker checks, blockers, files, dead ends, final text and usage, explicit `file_conflicts[]`, and a capsule filled in priority order. Missing or corrupt inputs are named in the report and make the command exit nonzero. `note block` stores a blocker that `run` and `wrap-claude` report as `program_status` `waiting`/`blocked` on their heartbeat.
- **Complete done-check history and richer `session_end`**: every `--done-check` result (pass, fail and cached pass) is stored in the ledger's `checks[]`; other commands are labelled `observed: exit=N`. `session_end` events carry bounded `final_text`, usage totals and optional `cost_usd`.
- **Prompt KV-cache miss monitor (`aether-agent`, `aether-rpc`, `aether-cli`)**: `KvCacheMonitor` tracks per-request prompt prefix hashes (`system`, `tools`, `messages`) and models implicit-cache provider tail gaps (`TailGapModel` with per-provider priors for OpenAI/Google and strict explicit-breakpoint checks for Anthropic), emitting classified `AgentEvent::KvCacheMiss` / `SubstrateEvent::KvCacheMiss` / RPC `cache/miss` notifications (`regression`, `prefix_changed`, `cold_or_stalled`) and summary counts in `aether run --json` while resetting cleanly across compaction and branch rollback.
- **Zero-daemon external workspace file-conflict advisory (`aether-exec`)**: `WorkspaceFileWatch` tracks BLAKE3 fingerprints of workspace files read or edited via `patch` and `exec` (capped at `256` files, metadata fast-path), silently refreshes across self-mutations, and injects a one-line `[workspace-conflict]` advisory across `aether run`, `aether serve`, and `aether wrap-claude` (`mcp-tools`) whenever another parallel worker or external actor modifies/deletes a tracked file.
- **Fail-closed RPC lifecycle & live 10-session swarm memory benchmark (`aether-rpc`, `aether-core`, `aether-cli`)**: Added `aether serve --cleanup-on-eof` (cancels active turns and reversibly archives temporary session files on stdin EOF), explicit `turn/outcome` (`success` + `stop_reason`) notifications, `server/metrics` (`sessions`, `live_rss_bytes`, `peak_rss_bytes`), and live 10-session concurrent `aether serve` memory measurement in `aether bench` (`[12]`).
- **Installers and update channels** — `install.sh` and `install.ps1` install nightly by default. Use `--stable` in the shell installer or `-Stable` in PowerShell for the latest stable release. `aether update` defaults to stable. Use `--nightly` for rolling builds or `--tag <TAG>` for a specific release.
- **Atomic self-update and nightly builds** — Successful CI runs on `main` publish macOS, Linux and Windows binaries, `SHA256SUMS.txt` and `manifest.json` to the rolling `nightly` prerelease. Check with `aether update --nightly --check` and install with `aether update --nightly`. The updater verifies SHA-256 and runs `--version` before replacing the executable. Downgrades require `--force`.
- **10-crate workspace architecture**: Split into focused crates (`aether-core`, `aether-auth`, `aether-wire`, `aether-agent`, `aether-exec`, `aether-policy`, `aether-supervisor`, `aether-mcp`, `aether-rpc`, `aether-cli`) with 402 passing macOS tests (`342` Linux) and zero clippy warnings.
- **Mid-stream 503/429/529 recovery & `retry-after` honoring (`aether-wire`, `aether-agent`, `aether-auth`)**: Retries uncommitted turns interrupted mid-response before tool calls begin (`tool_calls.is_empty()`), parsing `retry-after` / `retry-after-ms` headers and SSE JSON fields (up to `600s`), failing over immediately when another healthy vault account exists, and emitting `AgentEvent::StreamRetry`.
- **Multi-account `ClaudeAccountPool` billing/auth quarantine (`aether-agent`)**: Detects `401`/`403`/`billing`/`past due`/`plan has ended`/`invalid_grant` failures, quarantines dead slots for `3600s` (distinct from `60s` 429 cooldowns), and rotates immediately via `pick_next_healthy()`.
- **Per-run isolated ledgers (`note`), detached async jobs (`bg`), deterministic `--done-check` gates & `--receipt-cache`**: Universal swarm primitives with zero domain/git/cargo heuristics.
- **Fresh 108-run Polyglot benchmark records (`311bfa9`) & adaptive Light/Dark editorial documentation**: Refreshed `gpt-6.3-astra` vs `codex-cli 0.179.0` (`12.35×` fewer input tokens, `12/12` speed sweep, `4.29×` lower RSS) and `claude-sonnet-5-5` 3-way vs Stock `2.1.353` (`7.10×` fewer tokens, `1.17×` faster, `−55.6%` est. cost), plus `docs/CLI.md`, adaptive Light/Dark SVGs (`docs/media/*-{light,dark}.svg`), and redesigned GitHub Pages.
- **Explicit background-reap notice (`aether-exec`)**: `exec` is foreground-only; background `&` jobs are reaped when the command returns, and the result now says so explicitly instead of dropping them silently.
- **Isolated read-only scratch dir (`aether-exec`)**: under macOS Seatbelt `ReadOnly`, commands get a private `0700` scratch directory exposed as `TMPDIR` and `TMPPREFIX`, plus a `mktemp` shim that resolves inside it, so temp-file tools keep working without widening write access (`/tmp` and `/var/tmp` stay denied; `WorkspaceWrite` keeps the shared `/tmp`). The scratch path is only allowed when it is a real canonical directory outside the workspace and vault, and the scratch root is pinned against removal, rename, chmod, and symlink swap. macOS `/bin/sh` heredocs ignore `TMPDIR` and fail there with a one-line hint; use `zsh -fc` or `mktemp`.
- **Live running-command progress & advisory `StaleRepeat` hint (`aether-cli` `wrap-claude`)**: commands still running after 30 s report live progress, and repeated identical calls get an advisory (non-blocking) `StaleRepeat` hint.
- **Accurate partial-message progress (`aether-cli`)**: turn and output token progress is accurate for partial messages.
- **Redacted one-line failure reasons (`aether-cli` `wrap-claude`)**: failed runs report a one-line reason with secrets redacted.
- **OS host hint (`aether-core`)**: the `exec` tool description names the host (`macOS (BSD)`, `Linux (GNU)`, or `Unix`) and states `foreground-only, `&` jobs die on return`. Tool-schema estimate stays `<= 81` tokens (`80` at this revision; system prompt untouched at `145`).
- **Full-access `/bin/ps` Seatbelt allowance (`aether-exec`)**: the macOS Seatbelt profile runs `/bin/ps` unsandboxed (`(with no-sandbox)`) under `FullAccess` only.
- **Stdin prompt support (`aether-cli`)**: prompts can be supplied on stdin instead of `argv`.

### Fixed
- **Ledger integrity**: concurrent writers no longer lose records or relabel an agent claim as harness evidence. Each write holds an OS file lock across load, change and save, records have random IDs and merge by content, commands and reasons are redacted before storage, and an unreadable ledger is never overwritten.
- **Windows `AppExecutionAlias` Job Object breakout & orphan leak (`aether-exec`, `aether-supervisor`, `aether-mcp`, `aether-cli`)**:
  - `WindowsJobGuard` now tracks process `(pid, creation_time)` roots from `CREATE_SUSPENDED` spawn, queries `JobObjectBasicProcessIdList`, periodically snapshots `TH32CS_SNAPPROCESS` every `250 ms` during execution, sweeps escaped descendants (such as `Microsoft\WindowsApps\*.exe` Desktop Bridge / MSIX reparse-point breakouts) with `creation_time` PID-reuse verification inside `terminate_all` and `Drop`, and verifies `active_tree_processes() == 0` across both the Job Object and escaped descendants before reporting `full_tree_verified: true`.
  - Child `PATH` assembly on Windows (`shell`, `bg` runner, and `wrap-claude`) demotes `Microsoft\WindowsApps` alias directories to the tail so native Win32 binaries win when installed and remain trapped inside kernel `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` even on external hard kills; `aether doctor` warns when host `PATH` places `Microsoft\WindowsApps` ahead of native directories.
  - Windows `bg` jobs (`aether-supervisor/src/async_job.rs`) now spawn inside `WindowsJobGuard` via `wrap_std_child_in_kill_on_close_job` instead of a bare `Command::spawn()`.
- **Windows `sh.exe` backslash mangling (`aether-exec`)**: the command now reaches Git for Windows `sh.exe` through an `AETHER_SH_CMD` environment value evaluated by a fixed `-c` wrapper that unsets it first, so Cygwin argv parsing can no longer collapse `\\` in `a\\b` or `\\srv\share`.
- **Snapshot restore symlink traversal (`aether-exec`)**: restore unlinks a symlink (or junction) found where a snapshot file or directory belongs instead of writing or deleting through it, so targets outside the workspace stay untouched.
- **Windows `ReadOnly` backslash bypass (`aether-exec`)**: `r\m`, `g\it`, `p\ython`, and `c\p` are blocked because the filter now scans both the Windows-path and the POSIX-unescaped reading of a command.
- **Windows polish**: protected `.aether` / `.git/hooks` / `.git/config` components match case-insensitively; job startup resumes every thread of the suspended child and keeps caller creation flags; vault rename retries on sharing violations with 20/50/100/200 ms backoff; `.cmd` / `.bat` driver binaries are no longer rejected up front; the `cmd.exe` fallback note appears once per process; `aether doctor` uses the real shell probe; `wrap-claude` runs `claude` inside a kill-on-close Job Object so cancelling takes down its `node.exe` tree; release uploads name the exact per-target asset and fail on a missing file.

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
