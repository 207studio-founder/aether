# AETHER Harness Architecture (`aether`)

**AETHER** is a Rust-native, OAuth-subscription universal agent harness synthesized from Microsoft **Freehand**, Mario Zechner's **Pi**, OpenAI **Codex CLI**, Anthropic **Claude Code**, and real-world agentic production telemetry.

## 1. Extracted Philosophies & Destructive Re-Examination

| Reference Harness | Extracted Core Strength | Flaw Exposed by Destructive Review | AETHER's Solution |
| --- | --- | --- | --- |
| **Microsoft Freehand** | Bitter-Lesson ultra-short prompt, `bash`-first tool surface, model-managed memory, live resource meter | Editing `transcript.json` in-place mutates earlier tokens and invalidates KV prefix caches; raw `sed`/shell edits drift on whitespace; zero sandbox by default | **Append-only DAG + Persistent Lazy Masking (`compact_epoch`)** preserves 100% ancestor KV prefix hashes until intentional epoch compaction; **`patch(hash_replace)`** anchors edits with `<line>:<2hex>` |
| **Pi (`pi.dev`)** | Minimal tool core, 4 normalized wire protocols, branching JSONL tree sessions, RPC mode | Node.js/TypeScript startup latency & memory floor; lacks OS seatbelt isolation and structured Read/Cargo compaction | **Static Rust binary (4.6 MB, 2.15 ms p50 cold start, 3.42 MB RSS)** + 4 native streaming protocols + macOS Seatbelt SBPL + structured Read/Cargo/Diff/rg compactors |
| **OpenAI Codex CLI** | Rust systems kernel, decoupled NDJSON-RPC 2.0 App Server, OS-native sandboxes | Heavy tool schemas; lacks built-in multi-provider / multi-account OAuth pool + 429 rotation | **Universal 4-wire + 5-transport `EngineDriver`** + **AES-256-GCM Vault (`0o600` + `flock`)** + **Single-Flight OAuth Refresh + 429 Failover Pool** |
| **`TaskState`** Handoff + Idempotency | Limit resets re-read entire files; intermediate read-only files triggered ping-pong `sed` loops | Smart anti-ping-pong spill (**16 KB / 320 lines** shell, **12 KB / 300 lines** unbounded file read), **`prompt_cache_key`** KV pinning, exponential backoff (`401` force-refresh + `429/5xx` + `StreamClosed` turn recovery) |
| **Production Telemetry & Red-Team Audit** | Live traces showed `Read` = 66.6% of tool bytes, periodic routines = 47.7% of spend, limit restarts wasted tokens | Chat-as-unit-of-work re-reads 181K–367K contexts 100+ times; wrapper tax `τ > 1.0` adds overhead | **`DeterministicGate`** (0 LLM calls on unchanged ticks), **`InjectionMode::Native`** (`τ = 1.000`, 0 extra bytes), **`AuthBoundary`** TOS separation, **0 idle CLI processes** |

## 2. Workspace Architecture

```text
crates/
├── aether-core/   # Minimal prompt (145 tok) + 1 `exec` tool (80 tok), BlobStore (integrity verified),
│                  # SessionTree DAG (validated IDs, persisted epoch), ContextAssembler, Meter,
│                  # TaskState, ToolReceiptLedger, DeterministicGate
├── aether-auth/   # RFC 7636 PKCE + Loopback (timeout, CSRF, OpenRouter JSON), RFC 8628 Device Flow,
│                  # AES-256-GCM Vault (0o600 create_new + flock), Single-flight refresh, 429 pool
├── aether-wire/   # Bounded O(n) SseDecoder + strict UTF-8, OpenAI Chat, OpenAI Responses,
│                  # Anthropic Messages (ephemeral cache breakpoints), Google GenAI (thoughts tokens),
│                  # truncated-stream fail-closed WireClient
├── aether-policy/     # PolicyGate, macOS Seatbelt SBPL, workspace hook trust and configuration
├── aether-exec/       # Shell and hook execution, patch, compactors, drivers, snapshots, tool batches,
│                      # supervisor and job clients, Windows Job Objects, status writer
├── aether-supervisor/ # aether-supervisor helper, detached job runner, receipt service, status reader
├── aether-agent/      # AgentLoop, loop guard, routing, limits, media, exit checks and substrate events
├── aether-mcp/        # MCP tools server, wrap-claude, HTTP MCP bridge
├── aether-rpc/        # NDJSON-RPC 2.0 (aether serve), bg and note commands, application paths
└── aether-cli/        # aether binary, flags, configuration, UI and benchmarks
```

## 3. Universal Authentication & Commercial TOS Boundary

`aether-auth` and `aether-exec::driver::AuthBoundary` enforce clean separation between:
- `OfficialApiByok`: Official API keys and user-supplied endpoints (`OpenAI`, `Anthropic`, `Google`, `OpenRouter`, `Ollama`, custom).
- `OfficialCliNative`: Wrapping official CLIs (`claude`, `codex`, `gemini`, `pi`, `opencode`, `agy`) via their native authentication flows.
- `UserConfiguredOAuthPool`: Standard RFC 7636 PKCE (loopback + `S256` + constant-time CSRF `state`), RFC 8628 Device Flow (`authorization_pending` / `slow_down`), and user-configured `ExternalCmd` token bridges stored in an AES-256-GCM encrypted vault (`0o600` + `flock`).

## 4. 5-Transport `EngineDriver` & Zero-Tax `Native` Mode

`crates/aether-exec/src/driver.rs` unifies `DirectHttp`, `JsonRpc`, `StreamJson`, `Acp`, and `Pty` transports with declarative TOML manifests and three injection modes (`Native` with `0` extra bytes / `τ = 1.000`, `Assisted` with ~13 tokens, and `Managed`).

## 4a. `exec` Runtime Contract

- **Foreground-only**: the `exec` tool description declares the host (`macOS (BSD)` / `Linux (GNU)` / `Unix`, chosen by `cfg!(target_os)`) and that `&` jobs die on return; background jobs are reaped on return and the result says so.
- **Scratch isolation (macOS Seatbelt `ReadOnly` only)**: commands receive a private `0700` scratch dir exposed through `TMPDIR`, `TMPPREFIX`, and a `mktemp` shim, so temp files work while `/tmp` and `/var/tmp` stay denied. The Seatbelt profile allows writes under the scratch dir only when it is a real, canonical directory outside the workspace and vault, and pins the scratch root itself against removal, rename, and chmod. `WorkspaceWrite` keeps using the shared `/tmp`. macOS `/bin/sh` heredocs ignore `TMPDIR` and fail under `ReadOnly` (the result then carries a one-line hint); use `zsh -fc '...'`, `printf ... | cmd`, or `mktemp`.
- **Feedback (`aether-cli` `wrap-claude`)**: commands running past 30 s emit live progress, repeated identical calls get an advisory `StaleRepeat` hint, and failures carry a redacted one-line reason.
- **Sandbox**: `/bin/ps` runs unsandboxed (`(with no-sandbox)`) by Seatbelt only under `FullAccess`.
- **Prompt input**: prompts may arrive on stdin to stay off `argv`.

## 5. Measured Benchmark Results (Post-Audit Hardened Release Build)

All measurements below were observed directly after the dual Astra + Claude security audit fixes (`cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo build --release --target-dir target`, and `./target/release/aether bench`):

| Metric | Observed Measured Result (`v0.1.0` / `311bfa9`) |
| --- | --- |
| Workspace Test Suite (`cargo test --workspace`) | **402 passed, 0 failed, 0 warnings** on macOS arm64 (`342` on Linux aarch64; 10-crate workspace) |
| Clippy Lint Gate (`cargo clippy --workspace --all-targets -- -D warnings`) | **0 warnings, exit 0** |
| Release Binary Size (`target/release/aether`, macOS arm64) | **6.09 MiB** stripped (`lto = "thin"`, `codegen-units = 1`) |
| Cold Startup Latency (`aether bench`, `311bfa9`) | **min = 2.02 ms**, **p50 = 2.33 ms** |
| Live Process Max RSS (`getrusage`, `311bfa9`) | **3.94 MB** idle (Python tasks peak at **21.5 MB**) |
| Turn-0 Fixed Token Overhead | **197 est.** (**202** API tok on `gpt-6.3-astra`, **649** on `claude-sonnet-5-5`, **1,407** via `wrap-claude`; historical 3-tool `v0.1.0`: `538`) |
| Native Wrapper Tax (`InjectionMode::Native`) | **0 extra bytes** (`τ = 1.000`) |
| `Read(66%)+Cargo+Diff` Compaction | **48,367 B -> 7,495 B (84.5% byte cut)**, **12,093 -> 1,875 tokens (84.5% cut)**, `error_preserved = true` |
| 20-Turn Branch + Spill Session | **473,160 -> 14,911 tokens (31.7x lower)**, **72.6% avg prefix stability** |
| Limit-Hit `TaskState` Handoff + Idempotency | **63-token capsule** (vs 181K–367K full reload), `receipt_hit = true` |
| Deterministic Routine Pre-Gate (100 unchanged ticks) | **0 LLM calls dispatched** (0-token skip) |
| DAG Throughput (1,100 append/rewind ops) | **1.23 ms total (895,765 ops/s, 1.12 µs/op)** |
| Parallel Tool Batch (8x 50 ms tasks) | **494.1 ms sequential -> 66.9 ms parallel (7.38x speedup)** |
| **Aider Polyglot (3 Models × 12 Tasks)** | **Aether 36/36* pass (`698.37s`, `81.00 MB` RSS, `429,908` input tok)** vs **Codex CLI 36/36 pass (`1,097.85s`, `492.66 MB` RSS, `4,906,175` input tok)** -> **11.41x fewer input tokens, 6.08x lower memory, 1.57x faster** (`gpt-6.3-astra` refreshed on `311bfa9` vs `codex 0.179.0`: `98,508` vs `1,216,586`, `12.35x` fewer) |
